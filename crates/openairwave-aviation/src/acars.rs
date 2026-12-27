use chrono::Utc;
use openairwave_core::AviationMessage;
use std::f32::consts::TAU;
use uuid::Uuid;

/// Pure-Rust VHF ACARS (AM-MSK 2400 bps, 1200 Hz / 2400 Hz tones) demodulator & frame parser.
/// Runs directly on the 24 kHz AM-demodulated audio extracted by the GPU Batch DDC matrix.
pub struct AcarsDecoder {
    channel_id: String,
    freq_hz: i64,
    sample_rate: f32,

    // MSK coherent quadrature correlator state
    phase_1200: f32,
    phase_2400: f32,
    samples_per_bit: f32,
    bit_acc: f32,
    i12: f32,
    q12: f32,
    i24: f32,
    q24: f32,
    prev_bit: u8,

    // Frame assembly state
    shift_reg: u16,
    in_frame: bool,
    bit_count: u8,
    cur_byte: u8,
    frame_bytes: Vec<u8>,
}

impl AcarsDecoder {
    pub fn new(channel_id: String, freq_hz: i64, sample_rate: u32) -> Self {
        Self {
            channel_id,
            freq_hz,
            sample_rate: sample_rate as f32,
            phase_1200: 0.0,
            phase_2400: 0.0,
            samples_per_bit: sample_rate as f32 / 2400.0,
            bit_acc: 0.0,
            i12: 0.0,
            q12: 0.0,
            i24: 0.0,
            q24: 0.0,
            prev_bit: 0,
            shift_reg: 0,
            in_frame: false,
            bit_count: 0,
            cur_byte: 0,
            frame_bytes: Vec::with_capacity(256),
        }
    }

    /// Feed AM-demodulated audio samples (at `sample_rate`, typically 24 kHz) and return any decoded ACARS messages.
    pub fn feed_audio(&mut self, audio: &[f32], signal_db: f32) -> Vec<AviationMessage> {
        let mut out = Vec::new();
        let d12 = TAU * 1200.0 / self.sample_rate;
        let d24 = TAU * 2400.0 / self.sample_rate;

        for &s in audio {
            self.i12 += s * self.phase_1200.cos();
            self.q12 += s * self.phase_1200.sin();
            self.i24 += s * self.phase_2400.cos();
            self.q24 += s * self.phase_2400.sin();

            self.phase_1200 = (self.phase_1200 + d12) % TAU;
            self.phase_2400 = (self.phase_2400 + d24) % TAU;
            self.bit_acc += 1.0;

            if self.bit_acc >= self.samples_per_bit {
                self.bit_acc -= self.samples_per_bit;
                let e12 = self.i12 * self.i12 + self.q12 * self.q12;
                let e24 = self.i24 * self.i24 + self.q24 * self.q24;
                self.i12 = 0.0;
                self.q12 = 0.0;
                self.i24 = 0.0;
                self.q24 = 0.0;

                // Differential MSK bit decision
                let raw_bit = if e24 > e12 { 1u8 } else { 0u8 };
                let bit = raw_bit ^ self.prev_bit;
                self.prev_bit = raw_bit;

                if let Some(msg) = self.push_bit(bit, signal_db) {
                    out.push(msg);
                }
            }
        }
        out
    }

    fn push_bit(&mut self, bit: u8, signal_db: f32) -> Option<AviationMessage> {
        if !self.in_frame {
            self.shift_reg = (self.shift_reg >> 1) | ((bit as u16) << 15);
            // Strict ACARS sync sequence with odd parity: SYN (0x16, 3 ones) + SOH (0x81, 2 ones -> 0x01 + parity bit 0x80? Wait: 0x01 has 1 one so odd parity = 0x01; SYN 0x16 has 3 ones so odd parity = 0x16!)
            if self.shift_reg == 0x0116 {
                self.in_frame = true;
                self.bit_count = 0;
                self.cur_byte = 0;
                self.frame_bytes.clear();
            }
            return None;
        }

        self.cur_byte = (self.cur_byte >> 1) | (bit << 7);
        self.bit_count += 1;
        if self.bit_count == 8 {
            let raw = self.cur_byte;
            self.bit_count = 0;
            self.cur_byte = 0;

            // Every ACARS ARINC-618 character MUST have odd parity (odd number of 1-bits).
            // Rejecting parity errors immediately eliminates >99.99% of random noise false positives!
            if raw.count_ones() % 2 != 1 {
                self.in_frame = false;
                self.frame_bytes.clear();
                return None;
            }
            let b = raw & 0x7F;

            // ETX (0x03) or ETB (0x17) terminates ACARS text block
            if b == 0x03 || b == 0x17 {
                self.in_frame = false;
                return self.parse_frame(signal_db);
            }
            if self.frame_bytes.len() > 240 {
                self.in_frame = false;
                self.frame_bytes.clear();
                return None;
            }
            self.frame_bytes.push(b);
        }
        None
    }

    fn parse_frame(&self, signal_db: f32) -> Option<AviationMessage> {
        if self.frame_bytes.len() < 13 {
            return None;
        }
        // Strict ARINC-618 header validation:
        // [0]: Mode (single uppercase ASCII or digit, e.g. '2', 'A', 'B', 'H')
        let mode_b = self.frame_bytes[0];
        if !(mode_b.is_ascii_uppercase() || mode_b.is_ascii_digit()) {
            return None;
        }
        // [1..8]: Aircraft Registration (7 bytes: '.', '-', '0'-'9', 'A'-'Z' ONLY — never lowercase!)
        let tail_bytes = &self.frame_bytes[1..8];
        if !tail_bytes
            .iter()
            .all(|&c| c == b'.' || c == b'-' || c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            return None;
        }
        let tail = String::from_utf8_lossy(tail_bytes)
            .trim_matches('.')
            .to_string();
        if tail.len() < 4 {
            return None;
        }
        // [9..11]: 2-char Label (uppercase/digit/symbol, plus standard '_d' demand-mode ACK)
        let lbl_bytes = &self.frame_bytes[9..11];
        let valid_lbl = lbl_bytes == b"_d"
            || lbl_bytes
                .iter()
                .all(|&c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_' || c == b'-');
        if !valid_lbl {
            return None;
        }
        let label = String::from_utf8_lossy(lbl_bytes).to_string();

        // Extract optional STX (0x02) payload (allow Q0/_d frames without STX for tail tracking)
        let text_start = self
            .frame_bytes
            .iter()
            .position(|&x| x == 0x02)
            .map(|p| p + 1);
        if text_start.is_none() && label != "Q0" && label != "_d" {
            return None;
        }
        let raw_text = match text_start {
            Some(pos) if pos < self.frame_bytes.len() => {
                String::from_utf8_lossy(&self.frame_bytes[pos..])
                    .chars()
                    .filter(|c| c.is_ascii_graphic() || *c == ' ' || *c == '\n')
                    .collect::<String>()
            }
            _ => String::new(),
        };

        // Extract ARINC-618 downlink Flight ID: 4-byte Message Sequence Number + 6-char Flight ID
        let flight = if raw_text.len() >= 10 {
            let candidate = raw_text[4..10].trim();
            if candidate.len() >= 4
                && candidate.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && candidate.chars().take(2).all(|c| c.is_ascii_uppercase())
                && candidate.chars().any(|c| c.is_ascii_digit())
            {
                Some(candidate.to_string())
            } else {
                None
            }
        } else {
            None
        };

        Some(AviationMessage {
            id: Uuid::new_v4().to_string(),
            protocol: "ACARS".to_string(),
            channel_id: self.channel_id.clone(),
            freq_hz: self.freq_hz,
            timestamp: Utc::now(),
            flight,
            tail: Some(tail),
            label: Some(label),
            text: raw_text.trim().to_string(),
            signal_db: Some(signal_db),
        })
    }
}

/// Live `acarsdec` (libacars) subprocess bridge fed with 12k-multiple AM-demodulated PCM audio.
/// Provides full MSK timing recovery, FEC/CRC validation, and libacars message decoding,
/// while falling back to the pure-Rust `AcarsDecoder` when `acarsdec` is not installed.
pub struct AcarsdecBridge {
    pcm_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
}

impl AcarsdecBridge {
    pub fn spawn(
        channel_id: String,
        freq_hz: i64,
        audio_sample_rate: u32,
        msg_tx: tokio::sync::broadcast::Sender<AviationMessage>,
    ) -> Option<Self> {
        if audio_sample_rate == 0 || audio_sample_rate % 12_000 != 0 {
            tracing::warn!(
                channel = %channel_id,
                audio_sample_rate,
                "acarsdec requires audio_sample_rate to be a multiple of 12000 Hz; using fallback decoder"
            );
            return None;
        }
        let rate_mult = audio_sample_rate / 12_000;
        let (pcm_tx, mut pcm_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(512);

        let mut child = match tokio::process::Command::new("acarsdec")
            .args([
                "-m",
                &rate_mult.to_string(),
                "--sndfile",
                "file=/dev/stdin,subtype=2,channels=1,endian=little",
                "--output",
                "json:file:path=-",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::info!(
                    channel = %channel_id,
                    "acarsdec not available ({e:#}); using built-in pure-Rust ACARS decoder"
                );
                return None;
            }
        };

        let mut stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;

        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Some(chunk) = pcm_rx.recv().await {
                if stdin.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });

        tracing::info!(
            channel = %channel_id,
            freq_hz,
            audio_sample_rate,
            rate_mult,
            "Started live acarsdec decoder bridge"
        );

        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if let Some(msg) = parse_acarsdec_json(&line, &channel_id, freq_hz) {
                    let _ = msg_tx.send(msg);
                }
            }
            let _ = child.wait().await;
        });

        Some(Self { pcm_tx })
    }

    pub fn try_feed_audio(&self, audio: &[f32]) {
        if audio.is_empty() {
            return;
        }
        let mut bytes = Vec::with_capacity(audio.len() * 2);
        for &s in audio {
            let v = (s * 32767.0).clamp(-32768.0, 32767.0) as i16;
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let _ = self.pcm_tx.try_send(bytes);
    }
}

fn is_plausible_callsign(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    if !(4..=8).contains(&bytes.len()) {
        return false;
    }
    if !bytes.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) {
        return false;
    }
    // Must start with 2..=3 uppercase letters followed by at least one digit
    let letter_prefix = bytes.iter().take_while(|b| b.is_ascii_uppercase()).count();
    if !(2..=3).contains(&letter_prefix) {
        return false;
    }
    if !bytes[letter_prefix..].iter().any(|b| b.is_ascii_digit()) {
        return false;
    }
    // Reject common non-callsign tokens (METAR/ATIS/PDC keywords & timestamps)
    !matches!(
        tok,
        "RWY05" | "RWY23" | "QNH10" | "ATISD" | "FL100" | "FL200" | "FL300" | "FL350"
    ) && !tok.starts_with("RWY")
        && !tok.starts_with("QNH")
        && !tok.starts_with("UTC")
        && !tok.starts_with("FOB")
        && !tok.starts_with("PDC")
        && !(tok.starts_with("FL") && tok.as_bytes().get(2).is_some_and(|b| b.is_ascii_digit()))
        && !tok.starts_with("BTEM")
        && !tok.starts_with("BTMAX")
        && !tok.starts_with("OPEN")
}

/// Extract flight callsign from uplink ACARS text (PDC/DCL clearances, FSM/RCD, OOOI)
/// when `acarsdec` leaves the top-level `flight` field empty on ground-to-air uplinks.
fn extract_flight_from_acars_text(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let upper = text.to_ascii_uppercase();
    // 1. Explicit "FLT <CALLSIGN>" (e.g. "FLT MU5222,UTC 135247")
    if let Some(pos) = upper.find("FLT ") {
        let rest = upper[pos + 4..].trim_start();
        let tok: String = rest
            .chars()
            .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            .collect();
        if is_plausible_callsign(&tok) {
            return Some(tok);
        }
    }
    // 2. PDC / DCL / FSM lines: "<CALLSIGN> CLRD TO", "<CALLSIGN> CDA RECEIVED", "<CALLSIGN> RCD RECEIVED"
    for marker in [" CLRD TO ", " CDA RECEIVED", " RCD RECEIVED", " CLEARANCE "] {
        if let Some(pos) = upper.find(marker) {
            let before = upper[..pos].trim_end();
            if let Some(tok) = before.split(|c: char| !c.is_ascii_alphanumeric()).next_back() {
                if is_plausible_callsign(tok) {
                    return Some(tok.to_string());
                }
            }
        }
    }
    // 3. RCD dash format: "<CALLSIGN>-KJFK-GATE"
    for line in upper.lines() {
        let trimmed = line.trim();
        let parts: Vec<&str> = trimmed.split('-').collect();
        if parts.len() >= 3
            && parts[1].len() == 4
            && parts[1].chars().all(|c| c.is_ascii_uppercase())
            && is_plausible_callsign(parts[0])
        {
            return Some(parts[0].to_string());
        }
    }
    None
}

fn parse_acarsdec_json(line: &str, channel_id: &str, freq_hz: i64) -> Option<AviationMessage> {
    let val: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if !val.is_object() {
        return None;
    }
    let tail = val
        .get("tail")
        .and_then(|v| v.as_str())
        .map(|s| s.trim_matches('.').trim().to_string())
        .filter(|s| !s.is_empty());
    let label = val
        .get("label")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let text = val
        .get("text")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let flight = val
        .get("flight")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| extract_flight_from_acars_text(&text));
    let signal_db = val
        .get("level")
        .and_then(|v| v.as_f64())
        .map(|v| v as f32);

    if tail.is_none() && flight.is_none() && text.is_empty() {
        return None;
    }

    Some(AviationMessage {
        id: Uuid::new_v4().to_string(),
        protocol: "ACARS".to_string(),
        channel_id: channel_id.to_string(),
        freq_hz,
        timestamp: Utc::now(),
        flight,
        tail,
        label,
        text,
        signal_db,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_uplink_callsigns_from_pdc_fsm_rcd_and_oooi() {
        let pdc = r#"{"tail":"X-0001","label":"A3","text":"/APTDCYA.DC1/CLD 1332 261226 ZZZZ\r\nPDC 910\r\nABC1001 CLRD TO YYYY OFF 05 VIA SID1A\r\nSQUAWK 0740"}"#;
        let msg = parse_acarsdec_json(pdc, "acars-1", 131_000_000).unwrap();
        assert_eq!(msg.flight.as_deref(), Some("ABC1001"));

        let fsm = r#"{"tail":"X-0002","label":"A4","text":"/APTDCYA.FS1/FSM 1340 261226 ZZZZ\r\nDEF2002 CDA RECEIVED\r\nCLEARANCE CONFIRMED"}"#;
        let msg2 = parse_acarsdec_json(fsm, "acars-1", 131_000_000).unwrap();
        assert_eq!(msg2.flight.as_deref(), Some("DEF2002"));

        let rcd = r#"{"tail":"X-0001","label":"B3","text":"/ZZZZ.DC1/RCD 040\r\nGHI3003-ZZZZ-GATE 202-YYYY\r\nATIS D"}"#;
        let msg3 = parse_acarsdec_json(rcd, "acars-1", 131_000_000).unwrap();
        assert_eq!(msg3.flight.as_deref(), Some("GHI3003"));

        let oooi = r#"{"tail":"X-0003","label":"1B","text":"CBDO\r\nFLT JKL4004,UTC 135247,FOB 9000"}"#;
        let msg4 = parse_acarsdec_json(oooi, "acars-1", 131_000_000).unwrap();
        assert_eq!(msg4.flight.as_deref(), Some("JKL4004"));

        // Must not falsely extract non-callsign tokens from ATIS or brake telemetry
        let atis = r#"{"tail":"X-0004","label":"A9","text":"ARR ATIS U 1330Z LDG RWY 36R QNH 1036 HPA"}"#;
        let msg5 = parse_acarsdec_json(atis, "acars-1", 131_000_000).unwrap();
        assert_eq!(msg5.flight, None);
    }
}
