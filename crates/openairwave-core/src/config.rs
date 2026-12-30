use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::types::DemodMode;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub dsp: DspConfig,
    #[serde(default)]
    pub stt: SttConfig,
    #[serde(default)]
    pub llm: LlmConfig,
    #[serde(default)]
    pub adsb: AdsbConfig,
    #[serde(default)]
    pub devices: Vec<DeviceConfig>,
    #[serde(default)]
    pub channels: Vec<PinnedChannelConfig>,
}

impl AppConfig {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let raw = std::fs::read_to_string(path.as_ref())
            .with_context(|| format!("Failed to read config: {}", path.as_ref().display()))?;
        let cfg: Self = toml::from_str(&raw).context("Failed to parse TOML config")?;
        Ok(cfg)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_bind_addr")]
    pub bind_addr: String,
    #[serde(default = "default_recordings_dir")]
    pub recordings_dir: String,
    #[serde(default = "default_web_dir")]
    pub web_dir: String,
    /// Admin password for the WebUI configuration console (can also be overridden via OPENAIRWAVE_ADMIN_PASSWORD).
    #[serde(default = "default_admin_password")]
    pub admin_password: String,
    /// Optional separate password for non-admin listeners when `require_login_for_audio` is enabled.
    #[serde(default)]
    pub listener_password: String,
    /// Require login (listener or admin) before streaming live audio or playing back recordings.
    #[serde(default)]
    pub require_login_for_audio: bool,
    /// Max concurrent non-pinned free-tuning listeners (pinned channels are shared with unlimited listeners).
    #[serde(default = "default_max_dynamic_listeners")]
    pub max_dynamic_listeners: usize,
    /// Default SDR device profile selected when opening the WebUI (defaults to first enabled device).
    #[serde(default)]
    pub default_device_id: Option<String>,
    /// Default pinned channel tuned automatically when opening the WebUI (also selects its device & mode).
    #[serde(default)]
    pub default_channel_id: Option<String>,
    /// Default waterfall colormap (`openwebrx`, `blackgold`, `inferno`, `thermal`, `mono`).
    #[serde(default = "default_colormap")]
    pub default_colormap: String,
    /// Default right-hand feed tab (`timeline`, `transcripts`, `recordings`, `aviation`).
    #[serde(default = "default_tab")]
    pub default_tab: String,
    /// SQLite database path for persistent transcripts, recordings index, and aviation logs.
    #[serde(default = "default_db_path")]
    pub db_path: String,
    /// Maximum disk space (in MiB) allowed for saved WAV recordings. Oldest files are pruned automatically (0 = unlimited).
    #[serde(default = "default_max_recordings_mb")]
    pub max_recordings_mb: u64,
    /// Maximum age (in days) to retain SQLite transcript & aviation message rows (0 = unlimited).
    #[serde(default = "default_max_history_days")]
    pub max_history_days: u32,
    /// Optional comma-separated airport ICAO codes for live METAR/TAF weather ribbon (e.g. "KJFK" or "KJFK,KLGA").
    #[serde(default)]
    pub airport_icao: String,
    /// Enable nighttime low-load background compression of older `.wav` recordings via `ffmpeg`.
    #[serde(default)]
    pub auto_compress_enabled: bool,
    /// Target audio codec for nighttime compression: `"opus"` (`.ogg`, default), `"aac"` (`.m4a`), or `"flac"` (`.flac`).
    #[serde(default = "default_compress_codec")]
    pub auto_compress_codec: String,
    /// Local hour (0..=23) when nighttime compression window starts (default 2 = 02:00).
    #[serde(default = "default_compress_start_hour")]
    pub auto_compress_start_hour: u8,
    /// Local hour (0..=23) when nighttime compression window ends (default 6 = 06:00).
    #[serde(default = "default_compress_end_hour")]
    pub auto_compress_end_hour: u8,
    /// Minimum recording age in hours before compressing (avoids racing live STT backfill; default 6h).
    #[serde(default = "default_compress_min_age_hours")]
    pub auto_compress_min_age_hours: u32,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: default_bind_addr(),
            recordings_dir: default_recordings_dir(),
            web_dir: default_web_dir(),
            admin_password: default_admin_password(),
            listener_password: String::new(),
            require_login_for_audio: false,
            max_dynamic_listeners: default_max_dynamic_listeners(),
            default_device_id: None,
            default_channel_id: None,
            default_colormap: default_colormap(),
            default_tab: default_tab(),
            db_path: default_db_path(),
            max_recordings_mb: default_max_recordings_mb(),
            max_history_days: default_max_history_days(),
            airport_icao: String::new(),
            auto_compress_enabled: false,
            auto_compress_codec: default_compress_codec(),
            auto_compress_start_hour: default_compress_start_hour(),
            auto_compress_end_hour: default_compress_end_hour(),
            auto_compress_min_age_hours: default_compress_min_age_hours(),
        }
    }
}

fn default_bind_addr() -> String {
    "127.0.0.1:8073".to_string()
}
fn default_recordings_dir() -> String {
    "./data/recordings".to_string()
}
fn default_web_dir() -> String {
    "./web".to_string()
}
fn default_admin_password() -> String {
    String::new()
}
fn default_max_dynamic_listeners() -> usize {
    8
}
fn default_colormap() -> String {
    "openwebrx".to_string()
}
fn default_tab() -> String {
    "timeline".to_string()
}
fn default_db_path() -> String {
    "./data/openairwave.db".to_string()
}
fn default_max_recordings_mb() -> u64 {
    2048
}
fn default_max_history_days() -> u32 {
    30
}
fn default_compress_codec() -> String {
    "opus".to_string()
}
fn default_compress_start_hour() -> u8 {
    2
}
fn default_compress_end_hour() -> u8 {
    6
}
fn default_compress_min_age_hours() -> u32 {
    6
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DspConfig {
    #[serde(default = "default_backend")]
    pub backend: String,
    #[serde(default = "default_fft_size")]
    pub fft_size: usize,
    #[serde(default = "default_waterfall_fps")]
    pub waterfall_fps: u32,
    #[serde(default = "default_audio_sample_rate")]
    pub audio_sample_rate: u32,
}

impl Default for DspConfig {
    fn default() -> Self {
        Self {
            backend: default_backend(),
            fft_size: default_fft_size(),
            waterfall_fps: default_waterfall_fps(),
            audio_sample_rate: default_audio_sample_rate(),
        }
    }
}

fn default_backend() -> String {
    "auto".to_string()
}
fn default_fft_size() -> usize {
    65536
}
fn default_waterfall_fps() -> u32 {
    20
}
fn default_audio_sample_rate() -> u32 {
    24000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_stt_endpoint")]
    pub endpoint: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_stt_model")]
    pub model: String,
    #[serde(default = "default_stt_language")]
    pub language: String,
    #[serde(default)]
    pub default_prompt: String,
    #[serde(default = "default_stt_timeout")]
    pub timeout_secs: u64,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: default_stt_endpoint(),
            api_key: None,
            model: default_stt_model(),
            language: default_stt_language(),
            default_prompt: String::new(),
            timeout_secs: default_stt_timeout(),
        }
    }
}

fn default_stt_endpoint() -> String {
    "http://127.0.0.1:8090/v1/audio/transcriptions".to_string()
}
fn default_stt_model() -> String {
    "whisper-large-v3-turbo".to_string()
}
fn default_stt_language() -> String {
    "auto".to_string()
}
fn default_stt_timeout() -> u64 {
    20
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    #[serde(default)]
    pub enabled: bool,
    /// OpenAI-compatible chat completions endpoint (e.g. https://api.deepseek.com/v1/chat/completions).
    #[serde(default = "default_llm_endpoint")]
    pub endpoint: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_llm_model")]
    pub model: String,
    #[serde(default = "default_llm_timeout")]
    pub timeout_secs: u64,
    /// Optional custom system prompt for ATC transcript decoding/cleanup.
    /// When omitted or empty, OpenAirwave uses its built-in default aviation ATC prompt.
    #[serde(default)]
    pub system_prompt: Option<String>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: default_llm_endpoint(),
            api_key: None,
            model: default_llm_model(),
            timeout_secs: default_llm_timeout(),
            system_prompt: None,
        }
    }
}

fn default_llm_endpoint() -> String {
    "https://api.deepseek.com/v1/chat/completions".to_string()
}
fn default_llm_model() -> String {
    "deepseek-flash".to_string()
}
fn default_llm_timeout() -> u64 {
    12
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdsbConfig {
    #[serde(default)]
    pub enabled: bool,
    /// One or more comma/whitespace-separated URLs to `readsb` / `dump1090` / `tar1090` `aircraft.json` feeds.
    /// Multiple receivers are polled concurrently and merged by 24-bit ICAO transponder hex.
    #[serde(default = "default_adsb_url")]
    pub aircraft_json_url: String,
    #[serde(default = "default_adsb_poll_secs")]
    pub poll_secs: u64,
    /// Optional receiver station latitude/longitude for distance/bearing & polar radar scope.
    #[serde(default)]
    pub station_lat: Option<f64>,
    #[serde(default)]
    pub station_lon: Option<f64>,
    /// Persist compact daily ADS-B snapshots to `<data_dir>/adsb/YYYY-MM-DD.jsonl`.
    #[serde(default)]
    pub log_enabled: bool,
    /// Minimum interval in seconds between logged ADS-B snapshots (default: 5s -> ~40-60 MB/day).
    #[serde(default = "default_adsb_log_interval_secs")]
    pub log_interval_secs: u64,
    /// Hard daily log size cap in MB per UTC day (clamped to 10..=1024 MB, default: 512 MB).
    #[serde(default = "default_adsb_log_max_daily_mb")]
    pub log_max_daily_mb: u64,
    /// Opt-in online flight route lookup via `api.adsbdb.com` (legacy toggle; superseded by `route_provider`).
    #[serde(default)]
    pub route_lookup_enabled: bool,
    /// Flight route provider: `"off"`, `"adsbdb"`, `"adsblol"`, `"hexdb"`, `"flightaware"`, or `"custom"`.
    #[serde(default)]
    pub route_provider: String,
    /// Optional API key for `"flightaware"` (`x-apikey`) or `"custom"` (`Authorization: Bearer ...`).
    #[serde(default)]
    pub route_api_key: Option<String>,
    /// Custom route URL template containing `{callsign}` (used when `route_provider = "custom"`).
    #[serde(default)]
    pub route_custom_url: Option<String>,
}

impl AdsbConfig {
    /// Split `aircraft_json_url` into deduplicated feed URLs (comma, semicolon, or whitespace separated).
    pub fn parsed_urls(&self) -> Vec<String> {
        let mut out = Vec::new();
        for part in self
            .aircraft_json_url
            .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        {
            let u = part.trim();
            if !u.is_empty() && !out.iter().any(|existing: &String| existing == u) {
                out.push(u.to_string());
            }
        }
        out
    }

    /// Resolve effective route provider (`"off"`, `"adsbdb"`, `"adsblol"`, `"hexdb"`, `"flightaware"`, `"custom"`).
    pub fn effective_route_provider(&self) -> String {
        let p = self.route_provider.trim().to_ascii_lowercase();
        match p.as_str() {
            "off" | "adsbdb" | "adsblol" | "hexdb" | "flightaware" | "custom" => p,
            "" => {
                if self.route_lookup_enabled {
                    "adsbdb".to_string()
                } else {
                    "off".to_string()
                }
            }
            _ => "off".to_string(),
        }
    }
}

impl Default for AdsbConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            aircraft_json_url: default_adsb_url(),
            poll_secs: default_adsb_poll_secs(),
            station_lat: None,
            station_lon: None,
            log_enabled: false,
            log_interval_secs: default_adsb_log_interval_secs(),
            log_max_daily_mb: default_adsb_log_max_daily_mb(),
            route_lookup_enabled: false,
            route_provider: "off".to_string(),
            route_api_key: None,
            route_custom_url: None,
        }
    }
}

fn default_adsb_url() -> String {
    "http://127.0.0.1:8080/data/aircraft.json".to_string()
}
fn default_adsb_poll_secs() -> u64 {
    3
}
fn default_adsb_log_interval_secs() -> u64 {
    5
}
fn default_adsb_log_max_daily_mb() -> u64 {
    512
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceConfig {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub soapy_args: String,
    #[serde(default)]
    pub antenna: Option<String>,
    /// True over-the-air RF center frequency in Hz.
    pub center_freq_hz: i64,
    pub sample_rate_hz: u32,
    #[serde(default)]
    pub gain_db: Option<f64>,
    #[serde(default)]
    pub agc: bool,
    /// External hardware shifter / downconverter LO offset in Hz.
    /// Positive for downconverter (e.g. +100_000_000 maps 128 MHz RF -> 28 MHz IF on RX888).
    /// Negative for upconverter (e.g. -120_000_000).
    #[serde(default)]
    pub freq_offset_hz: i64,
    /// True when using high-side LO injection (f_IF = f_LO - f_RF), which inverts spectrum.
    #[serde(default)]
    pub invert_spectrum: bool,
    /// Oscillator PPM correction applied to hardware tuning & frequency mapping.
    #[serde(default)]
    pub ppm_correction: f64,
    #[serde(default = "default_ring_buffer_secs")]
    pub ring_buffer_secs: f32,
    #[serde(default = "default_max_ring_buffer_mb")]
    pub max_ring_buffer_mb: usize,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Automatically detect, mark, and record unknown active signals across the wideband spectrum.
    #[serde(default = "default_true")]
    pub auto_scan: bool,
    /// dB above per-bin background noise floor to trigger auto-discovery.
    #[serde(default = "default_auto_scan_threshold_db")]
    pub auto_scan_threshold_db: f32,
    /// Max simultaneous auto-discovered channels added to the GPU batch matrix.
    #[serde(default = "default_auto_scan_max_channels")]
    pub auto_scan_max_channels: usize,
    /// Frequency grid snap in Hz (25000 Hz for VHF airband).
    #[serde(default = "default_auto_scan_grid_hz")]
    pub auto_scan_grid_hz: i64,
    /// Also send auto-discovered voice recordings to the ATC STT engine.
    #[serde(default = "default_true")]
    pub auto_scan_stt: bool,
    /// Optional lower frequency bound (Hz) for auto-discovery scanner (defaults to 118 MHz in airband).
    #[serde(default)]
    pub auto_scan_min_freq_hz: Option<i64>,
    /// Optional upper frequency bound (Hz) for auto-discovery scanner (defaults to 136 MHz in airband).
    #[serde(default)]
    pub auto_scan_max_freq_hz: Option<i64>,
    /// Optional primary `device_id` that this SDR acts as a Voting Diversity Companion for.
    /// When explicitly set by the user, all in-band analog channels of the primary SDR are
    /// automatically mirrored onto this companion SDR for real-time Voting Diversity (live listen + recording).
    #[serde(default)]
    pub diversity_parent_id: Option<String>,
    /// Optional relative latency compensation in milliseconds (`-500..=500`) for Voting Diversity.
    /// Positive (`+ms`) means this SDR arrives later than peers (faster peers are delayed to align);
    /// negative (`-ms`) means this SDR arrives earlier (this SDR is delayed to align).
    #[serde(default)]
    pub diversity_delay_ms: f32,
}

fn default_ring_buffer_secs() -> f32 {
    15.0
}
fn default_max_ring_buffer_mb() -> usize {
    1024
}
fn default_true() -> bool {
    true
}
fn default_auto_scan_threshold_db() -> f32 {
    12.0
}
fn default_auto_scan_max_channels() -> usize {
    8
}
fn default_auto_scan_grid_hz() -> i64 {
    25_000
}

impl DeviceConfig {
    /// Convert a desired true RF frequency (Hz) to the physical SDR hardware IF frequency (Hz).
    pub fn rf_to_if_hz(&self, rf_hz: i64) -> f64 {
        let raw_if = if self.invert_spectrum {
            (self.freq_offset_hz - rf_hz) as f64
        } else {
            (rf_hz - self.freq_offset_hz) as f64
        };
        raw_if * (1.0 + self.ppm_correction * 1e-6)
    }

    /// Convert a physical SDR hardware IF frequency (Hz) back to true RF frequency (Hz).
    pub fn if_to_rf_hz(&self, if_hz: f64) -> i64 {
        let uncorr_if = if_hz / (1.0 + self.ppm_correction * 1e-6);
        let rf = if self.invert_spectrum {
            self.freq_offset_hz as f64 - uncorr_if
        } else {
            self.freq_offset_hz as f64 + uncorr_if
        };
        rf.round() as i64
    }

    /// Baseband offset (in Hz) of a target true RF frequency inside the digitized IQ stream.
    /// Automatically flips sign if `invert_spectrum` is true.
    pub fn baseband_offset_hz(&self, target_rf_hz: i64) -> f64 {
        let delta_rf = (target_rf_hz - self.center_freq_hz) as f64;
        if self.invert_spectrum {
            -delta_rf
        } else {
            delta_rf
        }
    }

    /// Return the trimmed, non-empty `diversity_parent_id` if this device is a companion SDR.
    pub fn diversity_parent(&self) -> Option<&str> {
        self.diversity_parent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != self.id.as_str())
    }

    /// Compute the effective ring buffer capacity in samples, bounded by `max_ring_buffer_mb`.
    /// Each stored sample is Complex<i16> (4 bytes).
    pub fn ring_buffer_capacity_samples(&self) -> usize {
        let requested = (self.sample_rate_hz as f64 * self.ring_buffer_secs.max(1.0) as f64) as usize;
        let max_samples = (self.max_ring_buffer_mb.max(16) * 1024 * 1024) / 4;
        requested.min(max_samples)
    }

    /// Returns `true` when `rf_freq_hz` (with `channel_bw_hz` margin) falls within this SDR's digitized passband.
    pub fn covers_rf_freq_hz(&self, rf_freq_hz: i64, channel_bw_hz: u32) -> bool {
        let half_sr = (self.sample_rate_hz as f64) * 0.5;
        let half_ch = (channel_bw_hz as f64) * 0.5;
        if half_sr <= half_ch {
            return false;
        }
        self.baseband_offset_hz(rf_freq_hz).abs() <= (half_sr - half_ch)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedChannelConfig {
    pub id: String,
    pub name: String,
    pub device_id: String,
    /// True over-the-air RF frequency in Hz.
    pub freq_hz: i64,
    pub mode: DemodMode,
    #[serde(default)]
    pub bandwidth_hz: Option<u32>,
    #[serde(default = "default_squelch_db")]
    pub squelch_db: f32,
    #[serde(default)]
    pub record: bool,
    #[serde(default)]
    pub stt_enabled: bool,
    #[serde(default)]
    pub stt_prompt: Option<String>,
    #[serde(default)]
    pub rtmp_url: Option<String>,
    #[serde(default)]
    pub tcp_bind: Option<String>,
}

fn default_squelch_db() -> f32 {
    6.0
}

impl PinnedChannelConfig {
    pub fn effective_bandwidth_hz(&self) -> u32 {
        self.bandwidth_hz.unwrap_or_else(|| self.mode.default_bandwidth_hz())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rx888_downconverter_mapping() {
        let dev = DeviceConfig {
            id: "rx888".into(),
            name: "RX888".into(),
            driver: "SDDC".into(),
            soapy_args: "driver=SDDC".into(),
            antenna: None,
            center_freq_hz: 128_000_000,
            sample_rate_hz: 32_000_000,
            gain_db: Some(20.0),
            agc: false,
            freq_offset_hz: 100_000_000,
            invert_spectrum: false,
            ppm_correction: 0.0,
            ring_buffer_secs: 10.0,
            max_ring_buffer_mb: 1024,
            enabled: true,
            auto_scan: true,
            auto_scan_threshold_db: 12.0,
            auto_scan_max_channels: 8,
            auto_scan_grid_hz: 25_000,
            auto_scan_stt: true,
            auto_scan_min_freq_hz: None,
            auto_scan_max_freq_hz: None,
            diversity_parent_id: None,
            diversity_delay_ms: 0.0,
        };
        assert!(dev.covers_rf_freq_hz(120_000_000, 10_000));
        assert!(!dev.covers_rf_freq_hz(145_000_000, 10_000));
        assert!((dev.rf_to_if_hz(128_000_000) - 28_000_000.0).abs() < 1e-3);
        assert_eq!(dev.if_to_rf_hz(28_000_000.0), 128_000_000);
        assert!((dev.baseband_offset_hz(120_000_000) - (-8_000_000.0)).abs() < 1e-3);

        // High-side LO inversion test (LO = 160 MHz -> 128 MHz RF maps to 32 MHz IF)
        let mut inv = dev.clone();
        inv.freq_offset_hz = 160_000_000;
        inv.invert_spectrum = true;
        assert!((inv.rf_to_if_hz(128_000_000) - 32_000_000.0).abs() < 1e-3);
        assert_eq!(inv.if_to_rf_hz(32_000_000.0), 128_000_000);
        // 120.0 MHz is below 128 MHz in RF, so with high-side inversion it appears at +8.0 MHz in IF
        assert!((inv.baseband_offset_hz(120_000_000) - 8_000_000.0).abs() < 1e-3);
    }

    #[test]
    fn test_adsb_parsed_urls() {
        let cfg = AdsbConfig {
            enabled: true,
            aircraft_json_url: " http://127.0.0.1:8088/aircraft.json , http://192.0.2.20:8088/aircraft.json;\nhttp://127.0.0.1:8088/aircraft.json ".into(),
            ..Default::default()
        };
        assert_eq!(
            cfg.parsed_urls(),
            vec![
                "http://127.0.0.1:8088/aircraft.json".to_string(),
                "http://192.0.2.20:8088/aircraft.json".to_string(),
            ]
        );
    }
}
