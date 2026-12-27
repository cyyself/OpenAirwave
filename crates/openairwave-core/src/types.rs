use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DemodMode {
    Am,
    Nfm,
    Wfm,
    Usb,
    Lsb,
    Acars,
    Vdl2,
}

impl DemodMode {
    pub fn default_bandwidth_hz(self) -> u32 {
        match self {
            DemodMode::Am => 10_000,
            DemodMode::Nfm => 12_500,
            DemodMode::Wfm => 180_000,
            DemodMode::Usb | DemodMode::Lsb => 3_000,
            DemodMode::Acars => 10_000,
            DemodMode::Vdl2 => 25_000,
        }
    }

    pub fn is_digital(self) -> bool {
        matches!(self, DemodMode::Acars | DemodMode::Vdl2)
    }
}

/// One logical channel row scheduled into the GPU Batch DDC matrix.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelSpec {
    pub id: String,
    pub device_id: String,
    /// Signed offset in Hz relative to the digitized baseband center (already inversion-adjusted).
    pub baseband_offset_hz: f64,
    /// True RF frequency in Hz (for UI/logging).
    pub rf_freq_hz: i64,
    pub bandwidth_hz: u32,
    pub mode: DemodMode,
    pub squelch_db: f32,
    /// How many seconds in the past to demodulate (0.0 = live).
    pub time_offset_secs: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceStatus {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub center_freq_hz: i64,
    pub sample_rate_hz: u32,
    pub freq_offset_hz: i64,
    pub invert_spectrum: bool,
    pub running: bool,
    pub buffer_seconds_available: f32,
    pub active_channels: usize,
    pub dsp_backend: String,
    pub dsp_frame_ms: f32,
    #[serde(default)]
    pub diversity_parent_id: Option<String>,
    #[serde(default)]
    pub diversity_delay_ms: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingEntry {
    pub id: String,
    pub channel_id: String,
    pub channel_name: String,
    pub device_id: String,
    pub freq_hz: i64,
    pub mode: DemodMode,
    pub started_at: DateTime<Utc>,
    pub duration_secs: f32,
    pub file_name: String,
    pub transcript: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub id: String,
    pub recording_id: Option<String>,
    pub channel_id: String,
    pub channel_name: String,
    pub freq_hz: i64,
    pub timestamp: DateTime<Utc>,
    pub duration_secs: f32,
    pub text: String,
    #[serde(default)]
    pub flight: Option<String>,
    pub audio_url: Option<String>,
    pub latency_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AviationMessage {
    pub id: String,
    pub protocol: String, // "ACARS" or "VDL2"
    pub channel_id: String,
    pub freq_hz: i64,
    pub timestamp: DateTime<Utc>,
    pub flight: Option<String>,
    pub tail: Option<String>,
    pub label: Option<String>,
    pub text: String,
    pub signal_db: Option<f32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Vdl2LinkStats {
    pub total_frames: u64,
    pub fec_corrected_frames: u64,
    pub total_fec_octets: u64,
    pub total_hdr_bits_fixed: u64,
    pub seq_tracked_frames: u64,
    pub seq_missed_frames: u64,
    pub avg_snr_db: Option<f32>,
    pub avg_freq_skew_hz: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamStatus {
    pub channel_id: String,
    pub channel_name: String,
    pub freq_hz: i64,
    pub rtmp_url: Option<String>,
    pub rtmp_connected: bool,
    pub tcp_bind: Option<String>,
    pub tcp_clients: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdsbAircraft {
    pub hex: String,
    pub flight: String,
    pub alt_baro: Option<i32>,
    pub gs: Option<f32>,
    pub track: Option<f32>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub squawk: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoDiscoveredSignal {
    pub id: String,
    pub device_id: String,
    pub freq_hz: i64,
    pub peak_snr_db: f32,
    pub active: bool,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub recording_count: u32,
}
