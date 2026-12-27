use chrono::Utc;
use num_complex::Complex;
use openairwave_core::{AviationMessage, Vdl2LinkStats};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use uuid::Uuid;

#[derive(Debug, Clone, Default)]
pub struct Vdl2FrameMeta {
    pub snr_db: Option<f32>,
    pub freq_skew_hz: Option<f32>,
    pub hdr_bits_fixed: u32,
    pub octets_corrected_by_fec: u32,
    /// `(src_addr, dst_addr, sseq)` for AVLC I-Frames (`frame_type == "I"`) to detect 0..7 sequence gaps.
    pub avlc_seq: Option<(String, String, u8)>,
}

/// Real-time VDL2 physical-layer FEC error & AVLC I-Frame sequence-gap packet loss tracker.
#[derive(Debug, Default)]
pub struct Vdl2StatsTracker {
    total_frames: u64,
    fec_corrected_frames: u64,
    total_fec_octets: u64,
    total_hdr_bits_fixed: u64,
    seq_tracked_frames: u64,
    seq_missed_frames: u64,
    ema_snr_db: Option<f32>,
    ema_freq_skew_hz: Option<f32>,
    last_seq: HashMap<(String, String), (u8, Instant)>,
}

impl Vdl2StatsTracker {
    pub fn record(&mut self, meta: &Vdl2FrameMeta, now: Instant) {
        self.total_frames = self.total_frames.saturating_add(1);
        if meta.octets_corrected_by_fec > 0 || meta.hdr_bits_fixed > 0 {
            self.fec_corrected_frames = self.fec_corrected_frames.saturating_add(1);
        }
        self.total_fec_octets = self
            .total_fec_octets
            .saturating_add(meta.octets_corrected_by_fec as u64);
        self.total_hdr_bits_fixed = self
            .total_hdr_bits_fixed
            .saturating_add(meta.hdr_bits_fixed as u64);

        if let Some(snr) = meta.snr_db.filter(|v| v.is_finite()) {
            self.ema_snr_db = Some(match self.ema_snr_db {
                Some(prev) => prev * 0.85 + snr * 0.15,
                None => snr,
            });
        }
        if let Some(skew) = meta.freq_skew_hz.filter(|v| v.is_finite()) {
            self.ema_freq_skew_hz = Some(match self.ema_freq_skew_hz {
                Some(prev) => prev * 0.85 + skew * 0.15,
                None => skew,
            });
        }

        if let Some((ref src, ref dst, sseq)) = meta.avlc_seq {
            let sseq = sseq & 0x07;
            self.seq_tracked_frames = self.seq_tracked_frames.saturating_add(1);
            if self.last_seq.len() >= 512 {
                self.last_seq
                    .retain(|_, (_, ts)| now.duration_since(*ts) <= Duration::from_secs(120));
            }
            let key = (src.clone(), dst.clone());
            if let Some(&(prev_sseq, prev_ts)) = self.last_seq.get(&key) {
                if now.duration_since(prev_ts) <= Duration::from_secs(120) {
                    let delta = (sseq + 8 - prev_sseq) & 0x07;
                    // delta == 0: retransmission; delta == 1: in-order next frame;
                    // delta in 2..=4: missed (delta - 1) frames; delta >= 5: link reset / wrap retransmit
                    if (2..=4).contains(&delta) {
                        self.seq_missed_frames =
                            self.seq_missed_frames.saturating_add((delta - 1) as u64);
                    }
                }
            }
            self.last_seq.insert(key, (sseq, now));
        }
    }

    pub fn snapshot(&self) -> Vdl2LinkStats {
        Vdl2LinkStats {
            total_frames: self.total_frames,
            fec_corrected_frames: self.fec_corrected_frames,
            total_fec_octets: self.total_fec_octets,
            total_hdr_bits_fixed: self.total_hdr_bits_fixed,
            seq_tracked_frames: self.seq_tracked_frames,
            seq_missed_frames: self.seq_missed_frames,
            avg_snr_db: self.ema_snr_db.map(|v| (v * 10.0).round() / 10.0),
            avg_freq_skew_hz: self.ema_freq_skew_hz.map(|v| v.round()),
        }
    }
}

/// GPU-fed VDL Mode 2 decoder bridge.
/// Feeds GPU-channelized narrowband S16_LE IQ directly into local `dumpvdl2` (zero csdr overhead)
/// and parses its JSON output into unified `AviationMessage` events (including full CPDLC / AVLC).
pub struct Vdl2Bridge {
    iq_tx: mpsc::Sender<Vec<u8>>,
    resamp_step: f64,
    resamp_phase: std::sync::Mutex<(f64, Complex<f32>)>,
}

impl Vdl2Bridge {
    pub fn spawn(
        channel_id: String,
        freq_hz: i64,
        iq_sample_rate: u32,
        msg_tx: tokio::sync::broadcast::Sender<AviationMessage>,
        stats: Arc<Mutex<Vdl2StatsTracker>>,
    ) -> Option<Self> {
        let (iq_tx, mut iq_rx) = mpsc::channel::<Vec<u8>>(512);

        // Resample channel IQ to 105,000 Hz and pass `--oversample 1`, because dumpvdl2 sets
        // its input sample rate to `105_000 * oversample` (passing 10 caused a 10x rate mismatch!).
        let target_rate = 105_000u32;
        let oversample = 1u32;
        let freq_str = freq_hz.to_string();

        let mut child = match Command::new("dumpvdl2")
            .args([
                "--iq-file",
                "-",
                "--sample-format",
                "S16_LE",
                "--oversample",
                &oversample.to_string(),
                "--centerfreq",
                &freq_str,
                "--output",
                "decoded:json:file:path=-",
                &freq_str,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(channel = %channel_id, "dumpvdl2 not available ({e:#}); VDL2 bridge disabled");
                return None;
            }
        };

        let mut stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;

        tokio::spawn(async move {
            while let Some(chunk) = iq_rx.recv().await {
                if stdin.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });

        tracing::info!(channel = %channel_id, freq_hz, iq_sample_rate, target_rate, oversample, "Started GPU-fed VDL2 decoder bridge");

        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if let Some((msg, meta)) = parse_dumpvdl2_json(&line, &channel_id, freq_hz) {
                    if let Ok(mut st) = stats.lock() {
                        st.record(&meta, Instant::now());
                    }
                    let _ = msg_tx.send(msg);
                }
            }
            let _ = child.wait().await;
        });

        Some(Self {
            iq_tx,
            resamp_step: (iq_sample_rate.max(1) as f64) / (target_rate as f64),
            resamp_phase: std::sync::Mutex::new((0.0, Complex::new(0.0, 0.0))),
        })
    }

    pub fn try_feed_iq(&self, iq: &[Complex<f32>]) {
        let Ok(mut st) = self.resamp_phase.lock() else {
            return;
        };
        let (mut phase, mut prev) = *st;
        let mut bytes = Vec::with_capacity(iq.len() * 4);
        for &s in iq {
            while phase < 1.0 {
                let t = phase as f32;
                let re = prev.re + (s.re - prev.re) * t;
                let im = prev.im + (s.im - prev.im) * t;
                let i = (re * 32767.0).clamp(-32768.0, 32767.0) as i16;
                let q = (im * 32767.0).clamp(-32768.0, 32767.0) as i16;
                bytes.extend_from_slice(&i.to_le_bytes());
                bytes.extend_from_slice(&q.to_le_bytes());
                phase += self.resamp_step;
            }
            phase -= 1.0;
            prev = s;
        }
        *st = (phase, prev);
        if !bytes.is_empty() {
            let _ = self.iq_tx.try_send(bytes);
        }
    }
}

fn parse_dumpvdl2_json(
    line: &str,
    channel_id: &str,
    freq_hz: i64,
) -> Option<(AviationMessage, Vdl2FrameMeta)> {
    let val: serde_json::Value = serde_json::from_str(line).ok()?;
    let vdl2 = val.get("vdl2")?;
    let sig_db = vdl2.get("sig_level").and_then(|v| v.as_f64()).map(|v| v as f32);
    let noise_db = vdl2
        .get("noise_level")
        .and_then(|v| v.as_f64())
        .map(|v| v as f32);
    let snr_db = match (sig_db, noise_db) {
        (Some(s), Some(n)) => Some(s - n),
        _ => None,
    };
    let freq_skew_hz = vdl2
        .get("freq_skew")
        .and_then(|v| v.as_f64())
        .map(|v| v as f32);
    let hdr_bits_fixed = vdl2
        .get("hdr_bits_fixed")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let octets_corrected_by_fec = vdl2
        .get("octets_corrected_by_fec")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let avlc = vdl2.get("avlc")?;
    let src_addr = avlc
        .get("src")
        .and_then(|s| s.get("addr"))
        .and_then(|a| a.as_str())
        .map(|s| s.to_string());
    let dst_addr = avlc
        .get("dst")
        .and_then(|s| s.get("addr"))
        .and_then(|a| a.as_str())
        .map(|s| s.to_string());
    let avlc_seq = if avlc.get("frame_type").and_then(|v| v.as_str()) == Some("I") {
        match (
            src_addr.clone(),
            dst_addr,
            avlc.get("sseq").and_then(|v| v.as_u64()),
        ) {
            (Some(src), Some(dst), Some(sseq)) if sseq <= 7 => Some((src, dst, sseq as u8)),
            _ => None,
        }
    } else {
        None
    };

    let acars = avlc.get("acars");
    let flight = acars
        .and_then(|a| a.get("flight"))
        .and_then(|f| f.as_str())
        .map(|s| s.to_string());
    let tail = acars
        .and_then(|a| a.get("reg"))
        .and_then(|r| r.as_str())
        .map(|s| s.trim_matches('.').to_string())
        .or(src_addr);
    let label = acars
        .and_then(|a| a.get("label"))
        .and_then(|l| l.as_str())
        .map(|s| s.to_string());

    let text = acars
        .and_then(|a| a.get("msg_text"))
        .and_then(|t| t.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            // Fall back to compact UTF-8-safe summary of AVLC / X.25 / CPDLC frame (up to 2048 chars so JSON stays intact)
            let s = avlc.to_string();
            if s.chars().count() > 2048 {
                let mut truncated: String = s.chars().take(2048).collect();
                truncated.push_str("...");
                truncated
            } else {
                s
            }
        });

    let msg = AviationMessage {
        id: Uuid::new_v4().to_string(),
        protocol: "VDL2".to_string(),
        channel_id: channel_id.to_string(),
        freq_hz,
        timestamp: Utc::now(),
        flight,
        tail,
        label,
        text,
        signal_db: sig_db,
    };
    let meta = Vdl2FrameMeta {
        snr_db,
        freq_skew_hz,
        hdr_bits_fixed,
        octets_corrected_by_fec,
        avlc_seq,
    };
    Some((msg, meta))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_fec_corrections_and_avlc_sequence_gaps() {
        let mut tracker = Vdl2StatsTracker::default();
        let t0 = Instant::now();

        let mk = |sseq: u8, fec: u32, hdr: u32| {
            format!(
                r#"{{"vdl2":{{"sig_level":-30.0,"noise_level":-50.0,"freq_skew":-120.0,"hdr_bits_fixed":{hdr},"octets_corrected_by_fec":{fec},"avlc":{{"src":{{"addr":"A1B2C3"}},"dst":{{"addr":"10C95A"}},"frame_type":"I","sseq":{sseq}}}}}}}"#
            )
        };

        let (_, m0) = parse_dumpvdl2_json(&mk(0, 0, 0), "vdl2", 136_975_000).unwrap();
        let (_, m1) = parse_dumpvdl2_json(&mk(1, 2, 0), "vdl2", 136_975_000).unwrap();
        let (_, m3) = parse_dumpvdl2_json(&mk(3, 0, 1), "vdl2", 136_975_000).unwrap(); // missed sseq=2 (1 frame)
        let (_, m3_dup) = parse_dumpvdl2_json(&mk(3, 0, 0), "vdl2", 136_975_000).unwrap(); // retransmit -> 0 missed

        tracker.record(&m0, t0);
        tracker.record(&m1, t0 + Duration::from_secs(1));
        tracker.record(&m3, t0 + Duration::from_secs(2));
        tracker.record(&m3_dup, t0 + Duration::from_secs(3));

        let snap = tracker.snapshot();
        assert_eq!(snap.total_frames, 4);
        assert_eq!(snap.fec_corrected_frames, 2);
        assert_eq!(snap.total_fec_octets, 2);
        assert_eq!(snap.total_hdr_bits_fixed, 1);
        assert_eq!(snap.seq_tracked_frames, 4);
        assert_eq!(snap.seq_missed_frames, 1);
        assert_eq!(snap.avg_snr_db, Some(20.0));
        assert_eq!(snap.avg_freq_skew_hz, Some(-120.0));
    }
}
