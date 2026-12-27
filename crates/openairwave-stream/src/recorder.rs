use anyhow::Result;
use chrono::{DateTime, Utc};
use openairwave_core::{DemodMode, RecordingEntry};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Pending raw PCM segment handed off from the real-time DSP thread to a background writer
/// (zero WAV encoding or disk I/O ever occurs on the DSP thread!).
#[derive(Debug, Clone)]
pub struct PendingRecording {
    pub entry: RecordingEntry,
    pub ended_at: DateTime<Utc>,
    pub sample_rate: u32,
    pub recordings_dir: PathBuf,
    pub samples: Vec<f32>,
    /// Mean open-squelch SNR in dB across this transmission (used for multi-SDR diversity selection).
    pub avg_snr_db: f32,
}

impl PendingRecording {
    /// Detect continuous static, broadband hiss, or unmodulated dead carriers before writing WAVs.
    /// Human speech has syllabic amplitude modulation (`p90/p10` of 20ms frame RMS >= ~1.85) and
    /// voice-band spectral tilt (`vh_ratio >= ~2.85`), whereas continuous static/carriers are flat.
    pub fn is_likely_static(&self) -> bool {
        if self.entry.mode.is_digital() {
            return false;
        }
        if self.samples.iter().any(|x| !x.is_finite()) {
            return true;
        }
        let fw = (self.sample_rate / 50).max(1) as usize; // 20ms frames
        if self.samples.len() < fw * 10 {
            return false;
        }
        let mut frms: Vec<f32> = Vec::with_capacity(self.samples.len() / fw);
        for chunk in self.samples.chunks_exact(fw) {
            let sum_sq: f32 = chunk.iter().map(|&x| x * x).sum();
            frms.push((sum_sq / fw as f32).sqrt());
        }
        if frms.len() < 10 {
            return false;
        }
        frms.sort_by(|a, b| a.total_cmp(b));
        let n = frms.len();
        let p10 = frms[n / 10];
        let p90 = frms[(n * 9) / 10];
        if p90 < 0.008 {
            return true; // Dead carrier / near-silence
        }
        let mod_ratio = p90 / p10.max(1e-6);
        let mean_rms = frms.iter().map(|&v| v as f64).sum::<f64>() / (n as f64);
        let var_rms = frms
            .iter()
            .map(|&v| {
                let d = v as f64 - mean_rms;
                d * d
            })
            .sum::<f64>()
            / (n as f64);
        let env_cv = (var_rms.sqrt() / mean_rms.max(1e-9)) as f32;

        // Sample-rate-normalized 1-pole ~1.8 kHz LPF vs high-frequency diff energy
        let sr = (self.sample_rate.max(8_000)) as f64;
        let alpha = (1.0 - (-2.0 * std::f64::consts::PI * 1800.0 / sr).exp()).clamp(0.05, 0.85);
        let mut hp_e = 0.0f64;
        let mut lp = 0.0f64;
        let mut lp_e = 0.0f64;
        let mut prev = self.samples[0] as f64;
        for &s in &self.samples[1..] {
            let x = s as f64;
            let d = x - prev;
            hp_e += d * d;
            prev = x;
            lp += alpha * (x - lp);
            lp_e += lp * lp;
        }
        let cnt = (self.samples.len() - 1).max(1) as f64;
        let vh_ratio = (lp_e / cnt) / (hp_e / cnt).max(1e-9);

        // Reject continuous broadband static/hiss, or long steady EMI hum/tone carriers
        // (pure 500/1000 Hz switching spurs have high vh_ratio but flat envelope CV < 0.28).
        (mod_ratio < 1.85 && vh_ratio < 2.85)
            || (self.entry.duration_secs >= 12.0 && env_cv < 0.28 && mod_ratio < 2.35)
    }

    /// Encode WAV in RAM and persist to disk (intended to run on a background blocking thread).
    /// Returns `(entry, wav_bytes_for_stt, persisted_disk_bytes)`.
    pub fn persist(self) -> Result<(RecordingEntry, Vec<u8>)> {
        let (entry, wav, _) = self.persist_with_codec(None)?;
        Ok((entry, wav))
    }

    /// Encode WAV in RAM; if `codec` is `Some("opus"|"aac"|"flac")`, transcode in RAM / `/tmp` tmpfs
    /// via `nice -n 19 ffmpeg` and write ONLY the compressed file once to SSD (zero `.wav` disk wear!),
    /// while still returning in-RAM `wav_bytes` for immediate STT transcription.
    pub fn persist_with_codec(
        mut self,
        codec: Option<&str>,
    ) -> Result<(RecordingEntry, Vec<u8>, u64)> {
        let wav_bytes = encode_wav_i16(&self.samples, self.sample_rate)?;
        if let Some(c) = codec {
            if let Some((ext, compressed)) = transcode_wav_in_ram(&wav_bytes, c) {
                if !compressed.is_empty() && compressed.len() < wav_bytes.len() {
                    if let Some(stem) = self.entry.file_name.strip_suffix(".wav") {
                        self.entry.file_name = format!("{stem}.{ext}");
                        let file_path = self.recordings_dir.join(&self.entry.file_name);
                        if let Some(parent) = file_path.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::write(&file_path, &compressed)?;
                        let sz = compressed.len() as u64;
                        return Ok((self.entry, wav_bytes, sz));
                    }
                }
            }
        }
        let file_path = self.recordings_dir.join(&self.entry.file_name);
        if let Some(parent) = file_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&file_path, &wav_bytes)?;
        let sz = wav_bytes.len() as u64;
        Ok((self.entry, wav_bytes, sz))
    }
}

/// Transcode in-RAM WAV bytes using `nice -n 19 ffmpeg` without touching SSD.
/// Uses pure stdin/stdout RAM pipes for `opus`/`flac`, and `/tmp` tmpfs only for `aac` (MP4 faststart).
fn transcode_wav_in_ram(wav_bytes: &[u8], codec: &str) -> Option<(&'static str, Vec<u8>)> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let c = codec.to_ascii_lowercase();
    if c == "aac" || c == "m4a" || c == "flac" {
        let (ext, args): (&'static str, &[&str]) = if c == "flac" {
            ("flac", &["-c:a", "flac", "-compression_level", "6", "-f", "flac"])
        } else {
            ("m4a", &["-c:a", "aac", "-b:a", "48k", "-movflags", "+faststart", "-f", "mp4"])
        };
        // Route seek-dependent containers (MP4 faststart / FLAC STREAMINFO) through `/tmp` tmpfs
        let tmp_out = std::env::temp_dir().join(format!("oaw_enc_{}.{ext}", Uuid::new_v4()));
        let spawn_res = Command::new("nice")
            .args(["-n", "19", "ffmpeg", "-y", "-nostdin", "-loglevel", "error", "-f", "wav", "-i", "pipe:0"])
            .args(args)
            .arg(&tmp_out)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let data = match spawn_res {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(wav_bytes);
                }
                match child.wait() {
                    Ok(st) if st.success() => std::fs::read(&tmp_out).ok(),
                    _ => None,
                }
            }
            Err(_) => None,
        };
        let _ = std::fs::remove_file(&tmp_out);
        return data.map(|b| (ext, b));
    }

    let (ext, args): (&'static str, &[&str]) = match c.as_str() {
        "opus" | "ogg" => ("ogg", &["-c:a", "libopus", "-b:a", "32k", "-application", "voip", "-f", "ogg", "pipe:1"]),
        _ => return None,
    };

    let mut child = Command::new("nice")
        .args(["-n", "19", "ffmpeg", "-nostdin", "-loglevel", "error", "-f", "wav", "-i", "pipe:0"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take();
    let output = std::thread::scope(|s| {
        if let Some(mut w) = stdin.take() {
            s.spawn(move || {
                let _ = w.write_all(wav_bytes);
            });
        }
        child.wait_with_output().ok()
    })?;
    if output.status.success() && !output.stdout.is_empty() {
        Some((ext, output.stdout))
    } else {
        None
    }
}

/// Squelch-triggered per-channel recorder with pre-roll ring buffer (prevents clipping PTT starts).
pub struct SquelchRecorder {
    channel_id: String,
    channel_name: String,
    device_id: String,
    freq_hz: i64,
    mode: DemodMode,
    sample_rate: u32,
    recordings_dir: PathBuf,

    preroll_max_samples: usize,
    preroll: VecDeque<f32>,

    active: bool,
    started_at: Option<DateTime<Utc>>,
    active_samples: Vec<f32>,
    snr_sum: f64,
    snr_frames: u32,
    min_duration_secs: f32,
    max_duration_secs: f32,
}

impl SquelchRecorder {
    pub fn new(
        channel_id: String,
        channel_name: String,
        device_id: String,
        freq_hz: i64,
        mode: DemodMode,
        sample_rate: u32,
        recordings_dir: impl AsRef<Path>,
    ) -> Self {
        let preroll_max_samples = (sample_rate as f32 * 0.35) as usize; // 350ms pre-roll
        Self {
            channel_id,
            channel_name,
            device_id,
            freq_hz,
            mode,
            sample_rate,
            recordings_dir: recordings_dir.as_ref().to_path_buf(),
            preroll_max_samples,
            preroll: VecDeque::with_capacity(preroll_max_samples + 1024),
            active: false,
            started_at: None,
            active_samples: Vec::new(),
            snr_sum: 0.0,
            snr_frames: 0,
            min_duration_secs: 0.6,
            max_duration_secs: 45.0,
        }
    }

    /// Feed pre-squelch audio samples + current squelch gate state.
    /// Returns `Some(PendingRecording)` without doing any blocking disk I/O on the DSP thread.
    pub fn feed(&mut self, samples: &[f32], squelch_open: bool) -> Option<PendingRecording> {
        self.feed_with_snr(samples, squelch_open, 0.0)
    }

    /// Feed pre-squelch audio samples + current squelch gate state + instantaneous SNR (dB).
    /// Returns `Some(PendingRecording)` without doing any blocking disk I/O on the DSP thread.
    pub fn feed_with_snr(
        &mut self,
        samples: &[f32],
        squelch_open: bool,
        snr_db: f32,
    ) -> Option<PendingRecording> {
        if samples.is_empty() {
            return None;
        }

        if squelch_open {
            if !self.active {
                self.active = true;
                self.started_at = Some(Utc::now());
                self.active_samples.clear();
                self.active_samples.extend(self.preroll.iter().copied());
                self.preroll.clear();
                self.snr_sum = 0.0;
                self.snr_frames = 0;
            }
            if snr_db.is_finite() {
                self.snr_sum += snr_db as f64;
                self.snr_frames = self.snr_frames.saturating_add(1);
            }
            self.active_samples.extend_from_slice(samples);

            let dur = self.active_samples.len() as f32 / self.sample_rate as f32;
            if dur >= self.max_duration_secs {
                return self.finalize();
            }
            None
        } else if self.active {
            self.finalize()
        } else {
            for &s in samples {
                if self.preroll.len() >= self.preroll_max_samples {
                    self.preroll.pop_front();
                }
                self.preroll.push_back(s);
            }
            None
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn flush(&mut self) -> Option<PendingRecording> {
        if self.active {
            self.finalize()
        } else {
            None
        }
    }

    fn finalize(&mut self) -> Option<PendingRecording> {
        self.active = false;
        let ended_at = Utc::now();
        let started_at = self.started_at.take().unwrap_or(ended_at);
        let duration_secs = self.active_samples.len() as f32 / self.sample_rate as f32;
        if duration_secs < self.min_duration_secs {
            self.active_samples.clear();
            return None;
        }

        let id = Uuid::new_v4().to_string();
        let ts = started_at.format("%Y%m%d_%H%M%S");
        let freq_mhz = self.freq_hz as f64 / 1_000_000.0;
        let safe_ch: String = self
            .channel_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .take(48)
            .collect();
        let sub_dir = started_at.format("%Y/%m/%d/%H/%M");
        let file_name = format!(
            "{}/{}_{}_{:.3}MHz_{}.wav",
            sub_dir,
            ts,
            safe_ch,
            freq_mhz,
            &id[..8]
        );

        let samples = std::mem::take(&mut self.active_samples);
        let entry = RecordingEntry {
            id,
            channel_id: self.channel_id.clone(),
            channel_name: self.channel_name.clone(),
            device_id: self.device_id.clone(),
            freq_hz: self.freq_hz,
            mode: self.mode,
            started_at,
            duration_secs,
            file_name,
            transcript: None,
        };

        let avg_snr_db = if self.snr_frames > 0 {
            (self.snr_sum / self.snr_frames as f64) as f32
        } else {
            0.0
        };
        self.snr_sum = 0.0;
        self.snr_frames = 0;

        Some(PendingRecording {
            entry,
            ended_at,
            sample_rate: self.sample_rate,
            recordings_dir: self.recordings_dir.clone(),
            samples,
            avg_snr_db,
        })
    }
}

pub fn encode_wav_i16(samples: &[f32], sample_rate: u32) -> Result<Vec<u8>> {
    let mut cursor = std::io::Cursor::new(Vec::with_capacity(samples.len() * 2 + 64));
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec)?;
        for &s in samples {
            let v = (s * 32767.0).clamp(-32768.0, 32767.0) as i16;
            writer.write_sample(v)?;
        }
        writer.finalize()?;
    }
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_pending(samples: Vec<f32>, sr: u32, dur: f32) -> PendingRecording {
        PendingRecording {
            entry: RecordingEntry {
                id: "test".into(),
                channel_id: "ch1".into(),
                channel_name: "Test".into(),
                device_id: "dev1".into(),
                freq_hz: 126_200_000,
                mode: DemodMode::Am,
                started_at: Utc::now(),
                duration_secs: dur,
                file_name: "test.wav".into(),
                transcript: None,
            },
            ended_at: Utc::now(),
            sample_rate: sr,
            recordings_dir: PathBuf::from("."),
            samples,
            avg_snr_db: 12.0,
        }
    }

    #[test]
    fn rejects_long_steady_emi_hum_but_preserves_syllabic_speech() {
        let sr = 16_000u32;
        let n = (sr as usize) * 15;
        // 1. Steady 1000 Hz + 500 Hz switching power-supply hum for 15s (high vh_ratio, flat envelope)
        let hum: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f32 / sr as f32;
                0.10 * (std::f32::consts::TAU * 1000.0 * t).sin()
                    + 0.06 * (std::f32::consts::TAU * 500.0 * t).sin()
            })
            .collect();
        assert!(mk_pending(hum, sr, 15.0).is_likely_static());

        // 2. Speech-like syllabic modulation (3 Hz syllable bursts with pauses) for 15s
        let speech: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let env = if ((t * 2.5) as usize) % 2 == 0 { 0.25 } else { 0.01 };
                env * (std::f32::consts::TAU * 700.0 * t).sin()
            })
            .collect();
        assert!(!mk_pending(speech, sr, 15.0).is_likely_static());
    }
}
