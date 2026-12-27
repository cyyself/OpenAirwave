use crate::db::Database;
use anyhow::Result;
use num_complex::Complex;
use openairwave_aviation::{AcarsDecoder, AcarsdecBridge, Vdl2Bridge, Vdl2StatsTracker};
use openairwave_core::{
    AdsbAircraft, AppConfig, AutoDiscoveredSignal, AviationMessage, DemodMode, DeviceConfig,
    DeviceStatus, PinnedChannelConfig, RecordingEntry, StreamStatus, TranscriptEntry,
};
use openairwave_dsp::{BatchChannelParam, BatchDdcEngine, ChannelDemodulator};
use openairwave_sdr::SdrSourceHandle;
use openairwave_stream::{RtmpPublisherHandle, SquelchRecorder, TcpBroadcasterHandle};
use openairwave_stt::{LlmClient, SttClient};
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

pub const WATERFALL_BINS: usize = 1024;

/// Dynamic interactive listener spawned by a WebSocket browser client.
#[derive(Clone)]
pub struct DynamicListener {
    pub id: String,
    pub device_id: String,
    pub rf_freq_hz: i64,
    pub mode: DemodMode,
    pub bandwidth_hz: u32,
    pub squelch_db: f32,
    /// Seconds in the past to demodulate (0.0 = live; e.g. 10.0 = 10 seconds ago).
    pub time_offset_secs: f32,
    pub audio_tx: broadcast::Sender<Vec<f32>>,
}

/// Binary waterfall frame broadcasted to all WebSocket viewers of a device.
#[derive(Clone)]
pub struct WaterfallPacket {
    pub device_id: String,
    pub center_freq_hz: i64,
    pub sample_rate_hz: u32,
    pub bins_u8: Vec<u8>,
}

/// Shared application state powering both the DSP workers and the Axum HTTP/WS server.
pub struct OpenAirwaveState {
    pub config: RwLock<AppConfig>,
    /// Active recordings directory frozen at startup so runtime WAV writes, HTTP serving,
    /// SQLite `audio_url` validation, and FIFO pruning never split-brain when Admin edits config.
    pub active_recordings_dir: PathBuf,
    pub db: Arc<Database>,
    pub disk_used_bytes: RwLock<u64>,
    pub disk_file_count: RwLock<usize>,
    pub stt_client: Arc<SttClient>,
    pub llm_client: Arc<LlmClient>,
    pub devices: RwLock<HashMap<String, Arc<DeviceRuntime>>>,
    pub listeners: RwLock<HashMap<String, Arc<RwLock<DynamicListener>>>>,
    /// Shared zero-extra-DSP audio fan-out for pinned channels (unlimited concurrent listeners).
    pub pinned_audio: RwLock<HashMap<String, broadcast::Sender<Vec<f32>>>>,
    /// Live per-channel / per-listener S-meter telemetry: `(signal_db, snr_db, squelch_open)`.
    pub channel_metrics: RwLock<HashMap<String, (f32, f32, bool)>>,
    /// Live nearby aircraft polled from optional `readsb`/`dump1090` `aircraft.json`, keyed by uppercase callsign.
    pub adsb_aircraft: RwLock<HashMap<String, AdsbAircraft>>,
    /// Timestamp of last successful ADS-B poll (used to expire stale snapshots >60s old).
    pub adsb_updated_at: RwLock<Option<Instant>>,
    pub recordings: RwLock<VecDeque<RecordingEntry>>,
    pub transcripts: RwLock<VecDeque<TranscriptEntry>>,
    pub aviation_msgs: RwLock<VecDeque<AviationMessage>>,
    pub discovered: RwLock<HashMap<String, AutoDiscoveredSignal>>,
    pub stream_statuses: RwLock<HashMap<String, StreamRuntimeInfo>>,
    /// In-RAM multi-SDR same-frequency selection diversity claims (picks highest-SNR receiver per transmission).
    pub diversity_claims: Mutex<Vec<DiversityClaim>>,
    /// Real-time Voting Diversity Hub inputs keyed by member `channel_id` (non-blocking `try_send` from DSP threads).
    pub diversity_tx: RwLock<HashMap<String, tokio::sync::mpsc::Sender<DiversityAudioFrame>>>,
    /// Real-time Voting Diversity audio fan-out keyed by member `channel_id` -> `(metric_key, voted_audio_tx)`.
    pub diversity_audio: RwLock<HashMap<String, (String, broadcast::Sender<Vec<f32>>)>>,
    /// Shutdown flags for running real-time Diversity Voting Hub tasks.
    pub diversity_stop_flags: Mutex<Vec<Arc<AtomicBool>>>,
    /// Short-window (`3s`) packet-level deduplication cache for multi-SDR ACARS / VDL2 decoding.
    pub aviation_dedup: Mutex<HashMap<String, Instant>>,
    /// Real-time VDL2 physical-layer FEC correction & AVLC I-Frame sequence-gap statistics.
    pub vdl2_stats: Arc<std::sync::Mutex<Vdl2StatsTracker>>,
    /// Assigned channels (direct + `__divshadow:...`) for `driver = "oaw-link"` remote edge devices.
    pub edge_channels: RwLock<HashMap<String, Vec<PinnedChannelConfig>>>,

    pub wf_tx: broadcast::Sender<WaterfallPacket>,
    pub transcript_tx: broadcast::Sender<TranscriptEntry>,
    pub recording_tx: broadcast::Sender<RecordingEntry>,
    pub aviation_tx: broadcast::Sender<AviationMessage>,
    pub discovered_tx: broadcast::Sender<AutoDiscoveredSignal>,
}

#[derive(Debug, Clone)]
pub struct DiversityAudioFrame {
    pub device_id: String,
    pub audio_f32: Vec<f32>,
    pub raw_audio_f32: Vec<f32>,
    pub signal_db: f32,
    pub snr_db: f32,
    pub squelch_open: bool,
}

#[derive(Debug, Clone)]
pub struct DiversityClaim {
    pub id: String,
    pub device_id: String,
    pub freq_bucket: i64,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub ended_at: chrono::DateTime<chrono::Utc>,
    pub avg_snr_db: f32,
    pub claimed_at: Instant,
}

pub struct StreamRuntimeInfo {
    pub channel_id: String,
    pub channel_name: String,
    pub freq_hz: i64,
    pub rtmp: Option<RtmpPublisherHandle>,
    pub tcp: Option<TcpBroadcasterHandle>,
}

pub struct DeviceRuntime {
    pub config: DeviceConfig,
    pub sdr: Mutex<Option<SdrSourceHandle>>,
    pub remote_online: AtomicBool,
    pub remote_conn_gen: std::sync::atomic::AtomicU64,
    pub backend_name: RwLock<String>,
    pub last_frame_ms: RwLock<f32>,
    pub active_channels: RwLock<usize>,
    pub stop_flag: Arc<AtomicBool>,
}

impl OpenAirwaveState {
    pub fn start(config: AppConfig, rt_handle: tokio::runtime::Handle) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&config.server.recordings_dir)?;
        let db = Arc::new(Database::open(&config.server.db_path)?);
        let max_bytes = config.server.max_recordings_mb.saturating_mul(1024 * 1024);
        let (init_used_bytes, init_file_count) = db.fast_disk_summary();
        let expired_rows = db.prune_old_history(config.server.max_history_days);
        tracing::info!(
            db_path = %config.server.db_path,
            used_mb = format!("{:.1}", init_used_bytes as f64 / (1024.0 * 1024.0)),
            max_mb = config.server.max_recordings_mb,
            files = init_file_count,
            expired_rows,
            "SQLite history store initialized (fast <5ms startup; background disk reconciliation scheduled)"
        );
        let stt_client = Arc::new(SttClient::new(config.stt.clone())?);
        let llm_client = Arc::new(LlmClient::new(config.llm.clone())?);

        let (wf_tx, _) = broadcast::channel(64);
        let (transcript_tx, _) = broadcast::channel(128);
        let (recording_tx, _) = broadcast::channel(128);
        let (aviation_tx, _) = broadcast::channel(256);
        let (discovered_tx, _) = broadcast::channel(128);

        let init_recs: VecDeque<_> = db.query_recordings(None, 500).into_iter().collect();
        let init_trs: VecDeque<_> = db.query_transcripts(None, None, 500).into_iter().collect();
        let init_avs: VecDeque<_> = db.query_aviation(500).into_iter().collect();

        let active_recordings_dir = PathBuf::from(&config.server.recordings_dir);
        let state = Arc::new(Self {
            config: RwLock::new(config.clone()),
            active_recordings_dir,
            db,
            disk_used_bytes: RwLock::new(init_used_bytes),
            disk_file_count: RwLock::new(init_file_count),
            stt_client,
            llm_client,
            devices: RwLock::new(HashMap::new()),
            listeners: RwLock::new(HashMap::new()),
            pinned_audio: RwLock::new(HashMap::new()),
            channel_metrics: RwLock::new(HashMap::new()),
            adsb_aircraft: RwLock::new(HashMap::new()),
            adsb_updated_at: RwLock::new(None),
            recordings: RwLock::new(init_recs),
            transcripts: RwLock::new(init_trs),
            aviation_msgs: RwLock::new(init_avs),
            discovered: RwLock::new(HashMap::new()),
            stream_statuses: RwLock::new(HashMap::new()),
            diversity_claims: Mutex::new(Vec::new()),
            diversity_tx: RwLock::new(HashMap::new()),
            diversity_audio: RwLock::new(HashMap::new()),
            diversity_stop_flags: Mutex::new(Vec::new()),
            aviation_dedup: Mutex::new(HashMap::new()),
            vdl2_stats: Arc::new(std::sync::Mutex::new(Vdl2StatsTracker::default())),
            edge_channels: RwLock::new(HashMap::new()),
            wf_tx,
            transcript_tx,
            recording_tx,
            aviation_tx,
            discovered_tx,
        });

        // Asynchronous startup disk reconciliation so 1M+ sharded WAVs never block HTTP/SDR boot
        {
            let st_rec = Arc::clone(&state);
            let rec_dir_bg = config.server.recordings_dir.clone();
            rt_handle.spawn(async move {
                let db_bg = Arc::clone(&st_rec.db);
                if let Ok(u) = tokio::task::spawn_blocking(move || {
                    db_bg.enforce_disk_quota(std::path::Path::new(&rec_dir_bg), max_bytes)
                })
                .await
                {
                    *st_rec.disk_used_bytes.write() = u.used_bytes;
                    *st_rec.disk_file_count.write() = u.file_count;
                }
            });
        }

        // Background STT Backfill Worker: automatically catches up untranscribed pinned-channel WAVs
        // from the last 24h whenever the STT server recovers from an outage or queue overflow.
        {
            let st_bf = Arc::clone(&state);
            rt_handle.spawn(async move {
                let mut tried: std::collections::HashSet<String> = std::collections::HashSet::new();
                let mut tick = tokio::time::interval(Duration::from_secs(20));
                tick.tick().await; // initial delay
                loop {
                    tick.tick().await;
                    if !st_bf.stt_client.is_enabled() {
                        continue;
                    }
                    if tried.len() > 4096 {
                        tried.clear();
                    }
                    let (rec_dir_s, stt_channels): (String, HashMap<String, Option<String>>) = {
                        let cfg = st_bf.config.read();
                        let ch_map = cfg
                            .channels
                            .iter()
                            .filter(|c| c.stt_enabled)
                            .map(|c| (c.id.clone(), c.stt_prompt.clone()))
                            .collect();
                        (st_bf.active_recordings_dir.to_string_lossy().to_string(), ch_map)
                    };
                    if stt_channels.is_empty() {
                        continue;
                    }
                    let enabled_ids: Vec<String> = stt_channels.keys().cloned().collect();
                    let candidates = st_bf
                        .db
                        .query_untranscribed_recordings(&enabled_ids, &tried, 24, 4);
                    for rec in candidates {
                        let audio_path = std::path::Path::new(&rec_dir_s).join(&rec.file_name);
                        let is_wav = rec.file_name.to_ascii_lowercase().ends_with(".wav");
                        let wav_bytes = if is_wav {
                            match tokio::fs::read(&audio_path).await {
                                Ok(b) => b,
                                Err(_) => {
                                    tried.insert(rec.id.clone());
                                    continue;
                                }
                            }
                        } else {
                            // Decode compressed .ogg/.m4a/.flac to raw 16k mono PCM16 in RAM, then wrap with
                            // a clean exact-length 44-byte WAV header (avoids non-seekable 0xFFFFFFFF pipe WAV headers!)
                            let p_dec = audio_path.clone();
                            let dec = tokio::task::spawn_blocking(move || {
                                std::process::Command::new("nice")
                                    .args(["-n", "19", "ffmpeg", "-nostdin", "-loglevel", "error", "-i"])
                                    .arg(&p_dec)
                                    .args(["-ar", "16000", "-ac", "1", "-f", "s16le", "-acodec", "pcm_s16le", "pipe:1"])
                                    .output()
                            })
                            .await;
                            match dec {
                                Ok(Ok(out)) if out.status.success() && !out.stdout.is_empty() => {
                                    let pcm = out.stdout;
                                    let data_len = pcm.len() as u32;
                                    let mut wav = Vec::with_capacity(44 + pcm.len());
                                    wav.extend_from_slice(b"RIFF");
                                    wav.extend_from_slice(&(36u32.saturating_add(data_len)).to_le_bytes());
                                    wav.extend_from_slice(b"WAVEfmt ");
                                    wav.extend_from_slice(&16u32.to_le_bytes());
                                    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
                                    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
                                    wav.extend_from_slice(&16000u32.to_le_bytes());
                                    wav.extend_from_slice(&(16000u32 * 2).to_le_bytes());
                                    wav.extend_from_slice(&2u16.to_le_bytes());
                                    wav.extend_from_slice(&16u16.to_le_bytes());
                                    wav.extend_from_slice(b"data");
                                    wav.extend_from_slice(&data_len.to_le_bytes());
                                    wav.extend_from_slice(&pcm);
                                    wav
                                }
                                _ => {
                                    tried.insert(rec.id.clone());
                                    continue;
                                }
                            }
                        };
                        let ended_at = rec.started_at
                            + chrono::Duration::milliseconds((rec.duration_secs * 1000.0) as i64);
                        let audio_url = format!("/api/recordings/{}", rec.file_name);
                        let rec_age_secs = (chrono::Utc::now() - rec.started_at).num_seconds();
                        let is_historical = rec_age_secs > 180;
                        let custom_prompt = stt_channels.get(&rec.channel_id).and_then(|p| p.as_deref());
                        let dynamic_prompt: Option<String> = if is_historical {
                            // Keep None when no channel-specific prompt so SttClient falls back to full default_prompt hotwords
                            custom_prompt.map(|s| s.to_string())
                        } else {
                            Some(build_contextual_atc_prompt(
                                &st_bf,
                                &rec.channel_id,
                                &rec.channel_name,
                                custom_prompt,
                            ))
                        };
                        match st_bf
                            .stt_client
                            .transcribe_wav(
                                wav_bytes,
                                &rec.channel_id,
                                &rec.channel_name,
                                rec.freq_hz,
                                rec.duration_secs,
                                ended_at,
                                Some(rec.id.clone()),
                                Some(audio_url),
                                dynamic_prompt.as_deref(),
                            )
                            .await
                        {
                            Ok(mut tr) => {
                                tried.insert(rec.id.clone());
                                if !is_junk_transcript(&tr.text) {
                                    if st_bf.llm_client.is_enabled() {
                                        let recent_ctx = if is_historical {
                                            String::new()
                                        } else {
                                            build_recent_freq_context(&st_bf, &rec.channel_id)
                                        };
                                        if let Ok(enr) = st_bf
                                            .llm_client
                                            .enrich_atc(&rec.channel_name, &tr.text, &recent_ctx)
                                            .await
                                        {
                                            if let Some(ref trace) = enr.trace {
                                                let _ = st_bf.db.insert_llm_log(
                                                    Some(&rec.id),
                                                    Some(&tr.id),
                                                    &rec.channel_id,
                                                    &rec.channel_name,
                                                    trace,
                                                );
                                            }
                                            tr.flight = enr.flight;
                                            tr.text = enr.text;
                                        }
                                    }
                                    if is_junk_transcript(&tr.text) {
                                        continue;
                                    }
                                    if tr.flight.is_none() {
                                        tr.flight = extract_offline_callsigns(&tr.text);
                                    }
                                    if let Ok(live_url) =
                                        st_bf.db.insert_transcript(&tr, std::path::Path::new(&rec_dir_s))
                                    {
                                        tr.audio_url = live_url;
                                    }
                                    {
                                        let mut q = st_bf.transcripts.write();
                                        if q.len() >= 500 {
                                            q.pop_back();
                                        }
                                        q.push_front(tr.clone());
                                    }
                                    let _ = st_bf.transcript_tx.send(tr);
                                    tracing::info!(channel = %rec.channel_id, rec_id = %rec.id, "Backfilled missed ATC transcript");
                                }
                            }
                            Err(e) => {
                                // STT still offline or queue busy — stop this tick and retry next tick
                                tracing::debug!(channel = %rec.channel_id, "STT backfill paused: {e:#}");
                                break;
                            }
                        }
                    }
                }
            });
        }

        // Background hot-reloadable ADS-B poller (`readsb` / `dump1090` aircraft.json; supports multiple merged receivers)
        {
            let st_adsb = Arc::clone(&state);
            rt_handle.spawn(async move {
                let http = match reqwest::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(3))
                    .build()
                {
                    Ok(c) => c,
                    Err(_) => return,
                };
                // Per-URL `(last_feed_now, last_advanced_at)` so out-of-phase 2s feeds never blink,
                // while any frozen remote `aircraft.json` ages out smoothly within 60s.
                let mut feed_trackers: HashMap<String, (Option<f64>, Instant)> = HashMap::new();
                let mut last_log_at: Option<Instant> = None;
                let mut log_cap_warned_day: Option<String> = None;
                loop {
                    let adsb_cfg = st_adsb.config.read().adsb.clone();
                    let urls = adsb_cfg.parsed_urls();
                    if !adsb_cfg.enabled || urls.is_empty() {
                        if !st_adsb.adsb_aircraft.read().is_empty() {
                            st_adsb.adsb_aircraft.write().clear();
                            *st_adsb.adsb_updated_at.write() = None;
                        }
                        feed_trackers.clear();
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        continue;
                    }
                    feed_trackers.retain(|k, _| urls.iter().any(|u| u == k));
                    let poll = adsb_cfg.poll_secs.max(1);

                    // Poll all configured ADS-B endpoints concurrently
                    let mut join_set = tokio::task::JoinSet::new();
                    for (idx, url) in urls.iter().cloned().enumerate() {
                        let client = http.clone();
                        join_set.spawn(async move {
                            let res = match client.get(&url).send().await {
                                Ok(resp) if resp.status().is_success() => {
                                    resp.json::<serde_json::Value>().await.ok()
                                }
                                _ => None,
                            };
                            (idx, url, res)
                        });
                    }

                    let mut fresh_feeds: Vec<(usize, serde_json::Value, f64)> = Vec::new();
                    while let Some(joined) = join_set.join_next().await {
                        let Ok((idx, url, Some(val))) = joined else {
                            continue;
                        };
                        let now_inst = Instant::now();
                        let feed_now = val.get("now").and_then(|v| v.as_f64());
                        let static_age = match feed_now {
                            Some(cur) => {
                                let entry = feed_trackers
                                    .entry(url)
                                    .or_insert((Some(cur), now_inst));
                                if entry.0.map(|prev| (cur - prev).abs() > 1e-6).unwrap_or(true) {
                                    entry.0 = Some(cur);
                                    entry.1 = now_inst;
                                }
                                entry.1.elapsed().as_secs_f64()
                            }
                            None => 0.0,
                        };
                        if static_age <= 60.0 {
                            fresh_feeds.push((idx, val, static_age));
                        }
                    }
                    fresh_feeds.sort_by_key(|(idx, _, _)| *idx);

                    let mut updated = false;
                    if !fresh_feeds.is_empty() {
                        let map = merge_adsb_feeds(&fresh_feeds);
                        // Optional compact daily ADS-B JSONL logger (strictly capped <= log_max_daily_mb)
                        if adsb_cfg.log_enabled && !map.is_empty() {
                            let interval = Duration::from_secs(adsb_cfg.log_interval_secs.max(1));
                            let due = last_log_at
                                .map(|t| t.elapsed() >= interval)
                                .unwrap_or(true);
                            if due {
                                last_log_at = Some(Instant::now());
                                let now_utc = chrono::Utc::now();
                                let day = now_utc.format("%Y-%m-%d").to_string();
                                let max_bytes = adsb_cfg.log_max_daily_mb.clamp(10, 1024) * 1024 * 1024;
                                let log_dir = st_adsb
                                    .active_recordings_dir
                                    .parent()
                                    .map(|p| p.join("adsb"))
                                    .unwrap_or_else(|| PathBuf::from("./data/adsb"));
                                let log_path = log_dir.join(format!("{day}.jsonl"));
                                let ac_rows: Vec<serde_json::Value> = map
                                    .values()
                                    .map(|a| {
                                        let flt_out = if a.flight.starts_with('#') {
                                            ""
                                        } else {
                                            a.flight.as_str()
                                        };
                                        serde_json::json!([
                                            a.hex,
                                            flt_out,
                                            a.alt_baro,
                                            a.gs,
                                            a.track,
                                            a.lat,
                                            a.lon,
                                            a.squawk
                                        ])
                                    })
                                    .collect();
                                let line = format!(
                                    "{{\"ts\":\"{}\",\"n\":{},\"ac\":{}}}\n",
                                    now_utc.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                                    ac_rows.len(),
                                    serde_json::Value::Array(ac_rows)
                                );
                                let warned_today = log_cap_warned_day.as_deref() == Some(day.as_str());
                                let res = tokio::task::spawn_blocking(move || -> Result<bool> {
                                    std::fs::create_dir_all(&log_dir)?;
                                    let cur_len = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
                                    if cur_len + (line.len() as u64) > max_bytes {
                                        return Ok(false);
                                    }
                                    use std::io::Write;
                                    let mut f = std::fs::OpenOptions::new()
                                        .create(true)
                                        .append(true)
                                        .open(&log_path)?;
                                    f.write_all(line.as_bytes())?;
                                    Ok(true)
                                })
                                .await;
                                if let Ok(Ok(false)) = res {
                                    if !warned_today {
                                        log_cap_warned_day = Some(day);
                                        tracing::warn!(
                                            max_daily_mb = adsb_cfg.log_max_daily_mb.clamp(10, 1024),
                                            "ADS-B daily log size cap reached; pausing ADS-B logging until next UTC day"
                                        );
                                    }
                                }
                            }
                        }
                        *st_adsb.adsb_aircraft.write() = map;
                        *st_adsb.adsb_updated_at.write() = Some(Instant::now());
                        updated = true;
                    }
                    // Expire stale ADS-B snapshot if poller has failed for >60s
                    if !updated {
                        let expired = st_adsb
                            .adsb_updated_at
                            .read()
                            .map(|t| t.elapsed() > Duration::from_secs(60))
                            .unwrap_or(false);
                        if expired {
                            st_adsb.adsb_aircraft.write().clear();
                            *st_adsb.adsb_updated_at.write() = None;
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(poll)).await;
                }
            });
        }

        // Background low-load audio compressor (WAV -> Opus/AAC/FLAC via `nice -n 19 ffmpeg`, temp in `/tmp` tmpfs)
        {
            let st_cmp = Arc::clone(&state);
            rt_handle.spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(60));
                let mut skipped_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
                tick.tick().await; // skip immediate boot tick
                loop {
                    tick.tick().await;
                    if skipped_ids.len() > 2000 {
                        skipped_ids.clear();
                    }
                    let srv = st_cmp.config.read().server.clone();
                    if !srv.auto_compress_enabled {
                        continue;
                    }
                    let hour = chrono::Local::now().format("%H").to_string().parse::<u8>().unwrap_or(0);
                    let start_h = srv.auto_compress_start_hour % 24;
                    let end_h = srv.auto_compress_end_hour % 24;
                    let in_window = if start_h == end_h {
                        true
                    } else if start_h < end_h {
                        hour >= start_h && hour < end_h
                    } else {
                        hour >= start_h || hour < end_h
                    };
                    if !in_window {
                        continue;
                    }
                    // Low-load guard: skip if 1-min system load exceeds 75% of CPU core count
                    if let Ok(la) = std::fs::read_to_string("/proc/loadavg") {
                        if let Some(load1) = la.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()) {
                            let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2) as f64;
                            if load1 > (cores * 0.75).max(1.5) {
                                tracing::debug!(load1, cores, "Skipping nighttime audio compression (system busy)");
                                continue;
                            }
                        }
                    }

                    let codec = srv.auto_compress_codec.to_ascii_lowercase();
                    let (ext, ff_args): (&str, Vec<&str>) = match codec.as_str() {
                        "aac" | "m4a" => ("m4a", vec!["-c:a", "aac", "-b:a", "48k", "-movflags", "+faststart", "-f", "mp4"]),
                        "flac" => ("flac", vec!["-c:a", "flac", "-compression_level", "6", "-f", "flac"]),
                        _ => ("ogg", vec!["-c:a", "libopus", "-b:a", "32k", "-application", "voip", "-f", "ogg"]),
                    };

                    let candidates = st_cmp
                        .db
                        .query_uncompressed_wavs(srv.auto_compress_min_age_hours, &skipped_ids, 120);
                    if candidates.is_empty() {
                        continue;
                    }
                    let rec_root = st_cmp.active_recordings_dir.clone();
                    let mut compressed_cnt = 0usize;
                    let mut saved_bytes = 0u64;
                    for (rec_id, old_rel, _old_sz) in candidates {
                        // Re-check enabled flag and window mid-batch so admin can stop immediately
                        let cur_srv = st_cmp.config.read().server.clone();
                        if !cur_srv.auto_compress_enabled {
                            break;
                        }
                        let cur_h = chrono::Local::now().format("%H").to_string().parse::<u8>().unwrap_or(0);
                        let sh = cur_srv.auto_compress_start_hour % 24;
                        let eh = cur_srv.auto_compress_end_hour % 24;
                        let still_in_win = if sh == eh { true } else if sh < eh { cur_h >= sh && cur_h < eh } else { cur_h >= sh || cur_h < eh };
                        if !still_in_win {
                            break;
                        }
                        let rel_p = std::path::Path::new(&old_rel);
                        if !rel_p.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
                            continue;
                        }
                        let Some(stem_rel) = old_rel.strip_suffix(".wav").or_else(|| old_rel.strip_suffix(".WAV")) else {
                            continue;
                        };
                        let new_rel = format!("{stem_rel}.{ext}");
                        let in_path = rec_root.join(&old_rel);
                        let out_path = rec_root.join(&new_rel);
                        // Encode into `/tmp` (tmpfs RAM disk) so temp buffers never wear SSD
                        let tmp_path = std::env::temp_dir().join(format!("oaw_cmp_{rec_id}.{ext}"));
                        if !in_path.exists() {
                            skipped_ids.insert(rec_id);
                            continue;
                        }

                        let args_owned: Vec<String> = ff_args.iter().map(|s| s.to_string()).collect();
                        let in_p = in_path.clone();
                        let tmp_p = tmp_path.clone();
                        let enc_res = tokio::task::spawn_blocking(move || {
                            let mut cmd = std::process::Command::new("nice");
                            cmd.args(["-n", "19", "ffmpeg", "-y", "-nostdin", "-loglevel", "error", "-i"])
                                .arg(&in_p)
                                .args(&args_owned)
                                .arg(&tmp_p);
                            cmd.status()
                        })
                        .await;

                        match enc_res {
                            Ok(Ok(st)) if st.success() => {
                                if let Ok(Some(freed)) = st_cmp.db.commit_compressed_recording(
                                    &rec_id,
                                    &old_rel,
                                    &new_rel,
                                    &in_path,
                                    &tmp_path,
                                    &out_path,
                                ) {
                                    // Keep in-memory ring buffers in sync with compressed file_name & audio_url
                                    let old_url = format!("/api/recordings/{old_rel}");
                                    let new_url = format!("/api/recordings/{new_rel}");
                                    {
                                        let mut recs = st_cmp.recordings.write();
                                        if let Some(r) = recs.iter_mut().find(|r| r.id == rec_id) {
                                            r.file_name = new_rel.clone();
                                        }
                                    }
                                    {
                                        let mut trs = st_cmp.transcripts.write();
                                        for t in trs.iter_mut() {
                                            if t.recording_id.as_deref() == Some(rec_id.as_str())
                                                || t.audio_url.as_deref() == Some(old_url.as_str())
                                            {
                                                t.audio_url = Some(new_url.clone());
                                            }
                                        }
                                    }
                                    if freed > 0 {
                                        saved_bytes = saved_bytes.saturating_add(freed);
                                        let mut used = st_cmp.disk_used_bytes.write();
                                        *used = used.saturating_sub(freed);
                                    }
                                    compressed_cnt += 1;
                                } else {
                                    skipped_ids.insert(rec_id);
                                }
                            }
                            Ok(Ok(st)) if st.code() == Some(127) => {
                                tracing::warn!("Nighttime audio compression skipped: `ffmpeg` not installed");
                                let _ = std::fs::remove_file(&tmp_path);
                                break;
                            }
                            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                                tracing::warn!("Nighttime audio compression skipped: `nice`/`ffmpeg` not installed");
                                break;
                            }
                            _ => {
                                skipped_ids.insert(rec_id);
                                let _ = std::fs::remove_file(&tmp_path);
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(120)).await;
                    }
                    if compressed_cnt > 0 {
                        tracing::info!(
                            codec = %codec,
                            files = compressed_cnt,
                            saved_mb = format!("{:.1}", saved_bytes as f64 / (1024.0 * 1024.0)),
                            "Nighttime low-load audio compression batch completed"
                        );
                    }
                }
            });
        }

        // 1. Open all enabled SDR devices first so we know which multi-SDR diversity pairs are active
        let mut started_devs: Vec<(DeviceConfig, Arc<DeviceRuntime>)> = Vec::new();
        let mut remote_devs: Vec<DeviceConfig> = Vec::new();
        for dev_cfg in config.devices.iter().filter(|d| d.enabled) {
            let drv = dev_cfg.driver.to_ascii_lowercase();
            if drv == "oaw-link" || drv == "remote" {
                let stop_flag = Arc::new(AtomicBool::new(false));
                let runtime = Arc::new(DeviceRuntime {
                    config: dev_cfg.clone(),
                    sdr: Mutex::new(None),
                    remote_online: AtomicBool::new(false),
                    remote_conn_gen: std::sync::atomic::AtomicU64::new(0),
                    backend_name: RwLock::new("OAW-Link (waiting)".to_string()),
                    last_frame_ms: RwLock::new(0.0),
                    active_channels: RwLock::new(0),
                    stop_flag,
                });
                state
                    .devices
                    .write()
                    .insert(dev_cfg.id.clone(), Arc::clone(&runtime));
                remote_devs.push(dev_cfg.clone());
                tracing::info!(
                    device = %dev_cfg.id,
                    "Registered OAW-Link remote edge device (awaiting /ws/edge connection)"
                );
                continue;
            }
            match SdrSourceHandle::start(dev_cfg.clone()) {
                Ok(sdr_handle) => {
                    let stop_flag = Arc::new(AtomicBool::new(false));
                    let runtime = Arc::new(DeviceRuntime {
                        config: dev_cfg.clone(),
                        sdr: Mutex::new(Some(sdr_handle)),
                        remote_online: AtomicBool::new(false),
                        remote_conn_gen: std::sync::atomic::AtomicU64::new(0),
                        backend_name: RwLock::new("initializing".to_string()),
                        last_frame_ms: RwLock::new(0.0),
                        active_channels: RwLock::new(0),
                        stop_flag: Arc::clone(&stop_flag),
                    });
                    state
                        .devices
                        .write()
                        .insert(dev_cfg.id.clone(), Arc::clone(&runtime));
                    started_devs.push((dev_cfg.clone(), runtime));
                }
                Err(e) => {
                    tracing::error!(device = %dev_cfg.id, "Failed to start SDR device: {e:#}");
                }
            }
        }

        // 2. Start real-time multi-SDR Voting Diversity Hubs ONLY for explicitly configured
        //    `diversity_parent_id` companion relationships (returns in-band shadow channels per companion)
        let mut shadow_by_dev = start_diversity_voting_hubs(&state, &config, &rt_handle);

        // Register direct + shadow channels for OAW-Link remote edge devices so `/ws/edge` can push `sync_channels`
        for dev_cfg in remote_devs {
            let mut assigned: Vec<PinnedChannelConfig> = config
                .channels
                .iter()
                .filter(|c| c.device_id == dev_cfg.id)
                .cloned()
                .collect();
            if let Some(shadows) = shadow_by_dev.remove(&dev_cfg.id) {
                assigned.extend(shadows);
            }
            {
                let mut pinned = state.pinned_audio.write();
                for ch in &assigned {
                    pinned
                        .entry(ch.id.clone())
                        .or_insert_with(|| broadcast::channel::<Vec<f32>>(512).0);
                }
            }
            state.edge_channels.write().insert(dev_cfg.id.clone(), assigned);
        }

        // 3. Spawn per-device DSP threads (primary + companion shadow channels stream into their hubs)
        for (dev_cfg, runtime) in started_devs {
            let mut pinned: Vec<PinnedChannelConfig> = config
                .channels
                .iter()
                .filter(|c| c.device_id == dev_cfg.id)
                .cloned()
                .collect();
            if let Some(shadows) = shadow_by_dev.remove(&dev_cfg.id) {
                pinned.extend(shadows);
            }

            let state_c = Arc::clone(&state);
            let rt_c = rt_handle.clone();
            let dsp_cfg = config.dsp.clone();
            let rec_dir = PathBuf::from(&config.server.recordings_dir);
            std::thread::Builder::new()
                .name(format!("dsp-{}", dev_cfg.id))
                .spawn(move || {
                    run_device_dsp_loop(
                        state_c,
                        runtime,
                        pinned,
                        dsp_cfg,
                        rec_dir,
                        rt_c,
                    );
                })?;
        }

        Ok(state)
    }

    /// Gracefully stop all DSP loops and SDR hardware handles (prevents USB3 FX3 lockups on SIGTERM).
    pub fn shutdown(&self) {
        for f in self.diversity_stop_flags.lock().drain(..) {
            f.store(true, Ordering::SeqCst);
        }
        let mut devs = self.devices.write();
        for (id, rt) in devs.drain() {
            rt.stop_flag.store(true, Ordering::SeqCst);
            if let Some(ref mut sdr) = *rt.sdr.lock() {
                sdr.stop();
            }
            tracing::info!(device = %id, "Stopped SDR device cleanly on shutdown");
        }
    }

    pub fn list_device_statuses(&self) -> Vec<DeviceStatus> {
        self.devices
            .read()
            .values()
            .map(|d| {
                let (avail, running) = match *d.sdr.lock() {
                    Some(ref sdr) => (sdr.ring_buffer.available_seconds(), sdr.is_running()),
                    None => (0.0, d.remote_online.load(Ordering::Relaxed)),
                };
                DeviceStatus {
                    id: d.config.id.clone(),
                    name: d.config.name.clone(),
                    driver: d.config.driver.clone(),
                    center_freq_hz: d.config.center_freq_hz,
                    sample_rate_hz: d.config.sample_rate_hz,
                    freq_offset_hz: d.config.freq_offset_hz,
                    invert_spectrum: d.config.invert_spectrum,
                    running,
                    buffer_seconds_available: avail,
                    active_channels: *d.active_channels.read(),
                    dsp_backend: d.backend_name.read().clone(),
                    dsp_frame_ms: *d.last_frame_ms.read(),
                    diversity_parent_id: d.config.diversity_parent_id.clone(),
                    diversity_delay_ms: d.config.diversity_delay_ms,
                }
            })
            .collect()
    }

    /// Publish a decoded ACARS / VDL2 message with 3-second packet-level deduplication across
    /// primary and diversity companion SDRs. Normalizes `__divshadow:<comp>:<ch>` channel IDs
    /// back to the logical primary channel ID. Returns `true` if published, `false` if deduplicated.
    pub fn publish_aviation_msg(&self, mut msg: AviationMessage) -> bool {
        if let Some(rest) = msg.channel_id.strip_prefix("__divshadow:") {
            if let Some((_, orig_ch)) = rest.split_once(':') {
                msg.channel_id = orig_ch.to_string();
            }
        }
        let key = aviation_dedup_key(&msg);
        let now = Instant::now();
        {
            let mut cache = self.aviation_dedup.lock();
            cache.retain(|_, ts| now.duration_since(*ts) <= Duration::from_secs(3));
            if cache.len() >= 2048 {
                cache.clear();
            }
            if cache.contains_key(&key) {
                return false;
            }
            cache.insert(key, now);
        }
        let _ = self.db.insert_aviation(&msg);
        {
            let mut q = self.aviation_msgs.write();
            if q.len() >= 500 {
                q.pop_back();
            }
            q.push_front(msg.clone());
        }
        let _ = self.aviation_tx.send(msg);
        true
    }

    pub fn list_stream_statuses(&self) -> Vec<StreamStatus> {
        self.stream_statuses
            .read()
            .values()
            .map(|s| StreamStatus {
                channel_id: s.channel_id.clone(),
                channel_name: s.channel_name.clone(),
                freq_hz: s.freq_hz,
                rtmp_url: s.rtmp.as_ref().map(|r| r.rtmp_url.clone()),
                rtmp_connected: s
                    .rtmp
                    .as_ref()
                    .map(|r| r.connected.load(Ordering::Relaxed))
                    .unwrap_or(false),
                tcp_bind: s.tcp.as_ref().map(|t| t.bind_addr.clone()),
                tcp_clients: s
                    .tcp
                    .as_ref()
                    .map(|t| t.clients.load(Ordering::Relaxed))
                    .unwrap_or(0),
            })
            .collect()
    }
}

struct PinnedChannelRuntime {
    cfg: PinnedChannelConfig,
    demod: ChannelDemodulator,
    recorder: Option<SquelchRecorder>,
    acars: Option<AcarsDecoder>,
    acars_bridge: Option<AcarsdecBridge>,
    vdl2: Option<Vdl2Bridge>,
    stream_tx: Option<broadcast::Sender<Vec<f32>>>,
    diversity_tx: Option<tokio::sync::mpsc::Sender<DiversityAudioFrame>>,
}

struct ListenerDemodState {
    mode: DemodMode,
    demod: ChannelDemodulator,
    cursor_sample: u64,
    last_time_offset: f32,
    td_lp: Complex<f32>,
}

struct AutoChannelRuntime {
    id: String,
    name: String,
    freq_hz: i64,
    demod: ChannelDemodulator,
    recorder: SquelchRecorder,
    last_active: Instant,
    created_at: Instant,
    current_snr_db: f32,
    evicted: bool,
}

fn run_device_dsp_loop(
    state: Arc<OpenAirwaveState>,
    runtime: Arc<DeviceRuntime>,
    pinned_cfgs: Vec<PinnedChannelConfig>,
    dsp_cfg: openairwave_core::DspConfig,
    rec_dir: PathBuf,
    rt_handle: tokio::runtime::Handle,
) {
    let dev_cfg = runtime.config.clone();
    let Some(rb) = runtime.sdr.lock().as_ref().map(|s| Arc::clone(&s.ring_buffer)) else {
        return;
    };

    let mut ddc = match BatchDdcEngine::new(
        &dsp_cfg.backend,
        dev_cfg.sample_rate_hz,
        WATERFALL_BINS,
        dev_cfg.invert_spectrum,
    ) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!(device = %dev_cfg.id, "Failed to init DSP engine: {e:#}");
            return;
        }
    };

    *runtime.backend_name.write() = ddc.backend_name();
    let fft_size = ddc.fft_size();
    let hop_size = ddc.hop_size();
    let ch_rate = ddc.channel_sample_rate_hz();
    let bin_hz = dev_cfg.sample_rate_hz as f64 / fft_size as f64;
    let audio_rate = dsp_cfg.audio_sample_rate as f64;

    // Initialize pinned channels (recorders, RTMP, TCP, ACARS, VDL2)
    let mut pinned_rt: Vec<PinnedChannelRuntime> = pinned_cfgs
        .into_iter()
        .map(|cfg| {
            let mut demod = ChannelDemodulator::new(cfg.mode, ch_rate, audio_rate, cfg.squelch_db);
            demod.set_bandwidth_hz(cfg.effective_bandwidth_hz());
            let off_hz = dev_cfg.baseband_offset_hz(cfg.freq_hz);
            let residual_hz = off_hz - (off_hz / bin_hz).round() * bin_hz;
            demod.set_fine_offset_hz(if dev_cfg.invert_spectrum { -residual_hz } else { residual_hz });
            let diversity_tx = state.diversity_tx.read().get(&cfg.id).cloned();
            let recorder = if diversity_tx.is_none() && (cfg.record || cfg.stt_enabled) {
                Some(SquelchRecorder::new(
                    cfg.id.clone(),
                    cfg.name.clone(),
                    dev_cfg.id.clone(),
                    cfg.freq_hz,
                    cfg.mode,
                    dsp_cfg.audio_sample_rate,
                    &rec_dir,
                ))
            } else {
                None
            };
            let (acars, acars_bridge) = if cfg.mode == DemodMode::Acars {
                let _guard = rt_handle.enter();
                let (ac_tx, mut ac_rx) = broadcast::channel::<AviationMessage>(64);
                let st_ac = Arc::clone(&state);
                let bridge = AcarsdecBridge::spawn(
                    cfg.id.clone(),
                    cfg.freq_hz,
                    dsp_cfg.audio_sample_rate,
                    ac_tx,
                );
                if bridge.is_some() {
                    tokio::spawn(async move {
                        loop {
                            let msg = match ac_rx.recv().await {
                                Ok(m) => m,
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => break,
                            };
                            st_ac.publish_aviation_msg(msg);
                        }
                    });
                    (None, bridge)
                } else {
                    (
                        Some(AcarsDecoder::new(
                            cfg.id.clone(),
                            cfg.freq_hz,
                            dsp_cfg.audio_sample_rate,
                        )),
                        None,
                    )
                }
            } else {
                (None, None)
            };
            let vdl2 = if cfg.mode == DemodMode::Vdl2 {
                let _guard = rt_handle.enter();
                let (vdl2_tx, mut vdl2_rx) = broadcast::channel::<AviationMessage>(64);
                let st_vdl = Arc::clone(&state);
                tokio::spawn(async move {
                    loop {
                        let msg = match vdl2_rx.recv().await {
                            Ok(m) => m,
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        };
                        st_vdl.publish_aviation_msg(msg);
                    }
                });
                Vdl2Bridge::spawn(
                    cfg.id.clone(),
                    cfg.freq_hz,
                    ch_rate.round() as u32,
                    vdl2_tx,
                    Arc::clone(&state.vdl2_stats),
                )
            } else {
                None
            };

            let (shared_audio_tx, _) = broadcast::channel::<Vec<f32>>(512);
            state
                .pinned_audio
                .write()
                .insert(cfg.id.clone(), shared_audio_tx.clone());

            let stream_tx = if cfg.rtmp_url.is_some() || cfg.tcp_bind.is_some() {
                let _guard = rt_handle.enter();
                let rtmp = cfg.rtmp_url.as_ref().map(|url| {
                    RtmpPublisherHandle::spawn(
                        cfg.id.clone(),
                        url.clone(),
                        dsp_cfg.audio_sample_rate,
                        shared_audio_tx.subscribe(),
                    )
                });
                let tcp = cfg.tcp_bind.as_ref().map(|bind| {
                    TcpBroadcasterHandle::spawn(cfg.id.clone(), bind.clone(), shared_audio_tx.clone())
                });
                state.stream_statuses.write().insert(
                    cfg.id.clone(),
                    StreamRuntimeInfo {
                        channel_id: cfg.id.clone(),
                        channel_name: cfg.name.clone(),
                        freq_hz: cfg.freq_hz,
                        rtmp,
                        tcp,
                    },
                );
                Some(shared_audio_tx)
            } else {
                Some(shared_audio_tx)
            };

            PinnedChannelRuntime {
                cfg,
                demod,
                recorder,
                acars,
                acars_bridge,
                vdl2,
                stream_tx,
                diversity_tx,
            }
        })
        .collect();

    let mut listener_states: HashMap<String, ListenerDemodState> = HashMap::new();
    let mut auto_channels: Vec<AutoChannelRuntime> = Vec::new();
    let mut scan_noise_floor = vec![-90.0f32; WATERFALL_BINS];
    let mut scan_noise_init = false;
    let mut scan_hits = vec![0u16; WATERFALL_BINS];

    let mut wb_block = vec![Complex::new(0.0f32, 0.0); fft_size];
    let mut rewind_block = vec![Complex::new(0.0f32, 0.0); fft_size];
    let mut read_cursor: u64 = 0;

    let wf_interval = Duration::from_secs_f64(1.0 / dsp_cfg.waterfall_fps.max(1) as f64);
    let mut last_wf_emit = Instant::now();
    let mut wf_accum = vec![-120.0f32; WATERFALL_BINS];
    let mut wf_count = 0u32;

    tracing::info!(
        device = %dev_cfg.id,
        backend = %ddc.backend_name(),
        fft_size,
        ch_rate,
        pinned = pinned_rt.len(),
        "DSP worker started"
    );

    let max_lag_samples = ((dev_cfg.sample_rate_hz as u64) / 2).max(fft_size as u64 * 32);

    while !runtime.stop_flag.load(Ordering::Relaxed) {
        let total = rb.total_written();
        if total < fft_size as u64 {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        if read_cursor == 0 || total.saturating_sub(read_cursor) > max_lag_samples {
            if read_cursor != 0 {
                tracing::warn!(
                    device = %dev_cfg.id,
                    lag_samples = total.saturating_sub(read_cursor),
                    max_lag_samples,
                    "DSP read_cursor fell behind; resyncing to live head"
                );
            }
            read_cursor = total.saturating_sub(fft_size as u64);
        }
        if read_cursor + fft_size as u64 > total {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        if !rb.read_window_cf32(read_cursor, &mut wb_block) {
            read_cursor = total.saturating_sub(fft_size as u64);
            continue;
        }
        let live_block_index = read_cursor / hop_size as u64;
        read_cursor += hop_size as u64;

        // Gather active dynamic listeners for this device
        let active_listeners: Vec<DynamicListener> = state
            .listeners
            .read()
            .values()
            .map(|l| l.read().clone())
            .filter(|l| l.device_id == dev_cfg.id)
            .collect();

        // Separate live listeners (time_offset_secs < 0.2) from time-shifted rewind listeners
        let mut live_listeners = Vec::new();
        let mut rewind_listeners = Vec::new();
        for l in active_listeners {
            if l.time_offset_secs >= 0.2 {
                rewind_listeners.push(l);
            } else {
                live_listeners.push(l);
            }
        }

        // Build unified batch matrix channel list: [pinned channels..., auto-discovered..., live listeners...]
        let auto_count_this_block = auto_channels.len();
        let mut batch_params =
            Vec::with_capacity(pinned_rt.len() + auto_count_this_block + live_listeners.len());
        for p in &pinned_rt {
            batch_params.push(BatchChannelParam {
                offset_hz: dev_cfg.baseband_offset_hz(p.cfg.freq_hz),
                bandwidth_hz: p.cfg.effective_bandwidth_hz() as f32,
                sideband: sideband_code(p.cfg.mode),
            });
        }
        for a in &auto_channels {
            batch_params.push(BatchChannelParam {
                offset_hz: dev_cfg.baseband_offset_hz(a.freq_hz),
                bandwidth_hz: 10_000.0,
                sideband: 0,
            });
        }
        for l in &live_listeners {
            batch_params.push(BatchChannelParam {
                offset_hz: dev_cfg.baseband_offset_hz(l.rf_freq_hz),
                bandwidth_hz: l.bandwidth_hz as f32,
                sideband: sideband_code(l.mode),
            });
        }
        *runtime.active_channels.write() = batch_params.len() + rewind_listeners.len();

        let t0 = Instant::now();
        let out = match ddc.process_block(live_block_index, &wb_block, &batch_params) {
            Ok(o) => o,
            Err(e) => {
                tracing::error!(device = %dev_cfg.id, "Batch DDC error: {e:#}");
                continue;
            }
        };
        let elapsed_ms = t0.elapsed().as_secs_f32() * 1000.0;
        *runtime.last_frame_ms.write() = elapsed_ms;

        // Accumulate waterfall peak-hold and emit at target FPS
        for (a, &v) in wf_accum.iter_mut().zip(out.waterfall_db.iter()) {
            if wf_count == 0 || v > *a {
                *a = v;
            }
        }
        wf_count += 1;
        let mut pending_new_auto: Vec<AutoChannelRuntime> = Vec::new();
        if last_wf_emit.elapsed() >= wf_interval {
            // Quantize dB [-110, -10] -> [0, 255]
            let bins_u8: Vec<u8> = wf_accum
                .iter()
                .map(|&db| (((db + 110.0) / 100.0).clamp(0.0, 1.0) * 255.0) as u8)
                .collect();
            let _ = state.wf_tx.send(WaterfallPacket {
                device_id: dev_cfg.id.clone(),
                center_freq_hz: dev_cfg.center_freq_hz,
                sample_rate_hz: dev_cfg.sample_rate_hz,
                bins_u8,
            });

            // Wideband Auto-Discovery Scanner: detect unmonitored active frequencies from shared GPU FFT
            if dev_cfg.auto_scan {
                if !scan_noise_init {
                    scan_noise_floor.copy_from_slice(&wf_accum);
                    scan_noise_init = true;
                } else {
                    let start_rf = dev_cfg.center_freq_hz - (dev_cfg.sample_rate_hz as i64 / 2);
                    let hz_per_bin = dev_cfg.sample_rate_hz as f64 / WATERFALL_BINS as f64;
                    let grid = dev_cfg.auto_scan_grid_hz.max(5_000);
                    let dc_center = WATERFALL_BINS / 2;
                    let in_airband = (108_000_000..=144_000_000).contains(&dev_cfg.center_freq_hz);
                    let min_rf = dev_cfg.auto_scan_min_freq_hz.unwrap_or(if in_airband { 118_000_000 } else { 0 });
                    let max_rf = dev_cfg.auto_scan_max_freq_hz.unwrap_or(if in_airband { 136_000_000 } else { i64::MAX });

                    // Refresh EMA-smoothed 3-bin peak wideband SNR for currently active auto channels
                    for a in &mut auto_channels {
                        let b = (((a.freq_hz - start_rf) as f64 / hz_per_bin).floor() as isize)
                            .clamp(0, (WATERFALL_BINS - 1) as isize) as usize;
                        let lo = b.saturating_sub(1);
                        let hi = (b + 1).min(WATERFALL_BINS - 1);
                        let mut peak_snr = 0.0f32;
                        for k in lo..=hi {
                            peak_snr = peak_snr.max((wf_accum[k] - scan_noise_floor[k]).max(0.0));
                        }
                        a.current_snr_db = 0.35 * peak_snr + 0.65 * a.current_snr_db;
                    }

                    // Gather all candidate bins sorted by SNR descending (Top-K strongest signals win!)
                    let mut candidates: Vec<(i64, f32)> = Vec::new();
                    for bin in 4..(WATERFALL_BINS - 4) {
                        // Skip DC spur region around center frequency
                        if (bin as isize - dc_center as isize).abs() <= 2 {
                            continue;
                        }
                        let v = wf_accum[bin];
                        let nf = scan_noise_floor[bin];
                        let snr = v - nf;
                        if snr < dev_cfg.auto_scan_threshold_db * 0.6 {
                            scan_noise_floor[bin] = 0.96 * nf + 0.04 * v;
                            scan_hits[bin] = 0;
                        } else if snr >= dev_cfg.auto_scan_threshold_db {
                            scan_hits[bin] = scan_hits[bin].saturating_add(1).min(6);
                            if scan_hits[bin] >= 3 {
                                let raw_rf = start_rf + ((bin as f64 + 0.5) * hz_per_bin) as i64;
                                let snapped_rf = ((raw_rf + grid / 2) / grid) * grid;
                                let is_acars_subband = in_airband && (131_400_000..=131_900_000).contains(&snapped_rf);
                                if snapped_rf < min_rf || snapped_rf > max_rf || is_acars_subband {
                                    continue;
                                }
                                if let Some(existing) = candidates.iter_mut().find(|(f, _)| (*f - snapped_rf).abs() < 15_000) {
                                    if snr > existing.1 {
                                        *existing = (snapped_rf, snr);
                                    }
                                } else {
                                    candidates.push((snapped_rf, snr));
                                }
                            }
                        } else {
                            scan_hits[bin] = scan_hits[bin].saturating_sub(1);
                        }
                    }
                    candidates.sort_by(|a, b| b.1.total_cmp(&a.1));

                    let mut evictions_this_tick = 0usize;
                    for (snapped_rf, snr) in candidates {
                        let covered_pinned = pinned_rt
                            .iter()
                            .any(|p| (p.cfg.freq_hz - snapped_rf).abs() < 15_000);
                        let covered_auto = auto_channels
                            .iter()
                            .any(|a| !a.evicted && (a.freq_hz - snapped_rf).abs() < 15_000)
                            || pending_new_auto
                                .iter()
                                .any(|a| (a.freq_hz - snapped_rf).abs() < 15_000);
                        if covered_pinned || covered_auto {
                            continue;
                        }

                        // If all auto slots are full, prefer evicting idle/unkeyed slots first (margin >= 3 dB);
                        // only preempt an actively recording slot after 3s dwell and >= 6 dB margin (max 2/tick).
                        let active_slots = auto_channels.iter().filter(|a| !a.evicted).count() + pending_new_auto.len();
                        if active_slots >= dev_cfg.auto_scan_max_channels {
                            if evictions_this_tick >= 2 {
                                break;
                            }
                            let victim = auto_channels
                                .iter()
                                .enumerate()
                                .filter(|(_, a)| {
                                    !a.evicted
                                        && !a.recorder.is_active()
                                        && a.created_at.elapsed() >= Duration::from_millis(500)
                                })
                                .min_by(|(_, a), (_, b)| a.current_snr_db.total_cmp(&b.current_snr_db))
                                .map(|(i, a)| (i, a.current_snr_db, 3.0f32))
                                .or_else(|| {
                                    auto_channels
                                        .iter()
                                        .enumerate()
                                        .filter(|(_, a)| !a.evicted && a.created_at.elapsed() >= Duration::from_secs(3))
                                        .min_by(|(_, a), (_, b)| a.current_snr_db.total_cmp(&b.current_snr_db))
                                        .map(|(i, a)| (i, a.current_snr_db, 6.0f32))
                                });
                            if let Some((weak_idx, weak_snr, margin)) = victim {
                                if snr >= weak_snr + margin {
                                    auto_channels[weak_idx].evicted = true;
                                    evictions_this_tick += 1;
                                    tracing::info!(
                                        device = %dev_cfg.id,
                                        evicted_mhz = auto_channels[weak_idx].freq_hz as f64 / 1e6,
                                        evicted_snr = weak_snr,
                                        new_mhz = snapped_rf as f64 / 1e6,
                                        new_snr = snr,
                                        "Preempted weaker auto-scan slot for stronger signal"
                                    );
                                } else {
                                    break; // Candidates are sorted by SNR desc; remaining are even weaker
                                }
                            } else {
                                break;
                            }
                        }

                        let id = format!("auto-{}", snapped_rf);
                        let name = format!("AUTO {:.3}", snapped_rf as f64 / 1e6);
                        tracing::info!(
                            device = %dev_cfg.id,
                            freq_mhz = snapped_rf as f64 / 1e6,
                            snr_db = snr,
                            "Auto-discovered unmonitored active signal; allocating GPU matrix row"
                        );
                        let mut auto_demod = ChannelDemodulator::new(
                            DemodMode::Am,
                            ch_rate,
                            audio_rate,
                            6.5,
                        );
                        let off_hz = dev_cfg.baseband_offset_hz(snapped_rf);
                        let residual_hz = off_hz - (off_hz / bin_hz).round() * bin_hz;
                        auto_demod.set_fine_offset_hz(if dev_cfg.invert_spectrum {
                            -residual_hz
                        } else {
                            residual_hz
                        });
                        auto_demod.seed_active_snr_db(snr);
                        pending_new_auto.push(AutoChannelRuntime {
                            id: id.clone(),
                            name: name.clone(),
                            freq_hz: snapped_rf,
                            demod: auto_demod,
                            recorder: SquelchRecorder::new(
                                id.clone(),
                                name,
                                dev_cfg.id.clone(),
                                snapped_rf,
                                DemodMode::Am,
                                dsp_cfg.audio_sample_rate,
                                &rec_dir,
                            ),
                            last_active: Instant::now(),
                            created_at: Instant::now(),
                            current_snr_db: snr,
                            evicted: false,
                        });
                        let now = chrono::Utc::now();
                        let sig = {
                            let mut map = state.discovered.write();
                            if map.len() >= 256 {
                                let evict_k = map
                                    .iter()
                                    .filter(|(_, v)| !v.active)
                                    .min_by_key(|(_, v)| v.last_seen)
                                    .or_else(|| map.iter().min_by_key(|(_, v)| v.last_seen))
                                    .map(|(k, _)| k.clone());
                                if let Some(oldest_k) = evict_k {
                                    map.remove(&oldest_k);
                                }
                            }
                            let entry = map.entry(id.clone()).or_insert_with(|| {
                                AutoDiscoveredSignal {
                                    id: id.clone(),
                                    device_id: dev_cfg.id.clone(),
                                    freq_hz: snapped_rf,
                                    peak_snr_db: snr,
                                    active: true,
                                    first_seen: now,
                                    last_seen: now,
                                    recording_count: 0,
                                }
                            });
                            entry.active = true;
                            entry.last_seen = now;
                            if snr > entry.peak_snr_db {
                                entry.peak_snr_db = snr;
                            }
                            entry.clone()
                        };
                        let _ = state.discovered_tx.send(sig);
                    }
                }
            }

            wf_count = 0;
            last_wf_emit = Instant::now();
        }

        // Dispatch pinned channel outputs (collect metrics locally, flush in one microsecond lock at 20 Hz)
        let publish_metrics = wf_count == 0;
        let mut pending_metrics: Vec<(usize, f32, f32, bool)> = if publish_metrics {
            Vec::with_capacity(pinned_rt.len())
        } else {
            Vec::new()
        };
        for (idx, p) in pinned_rt.iter_mut().enumerate() {
            if idx >= out.channels.len() {
                break;
            }
            let iq = &out.channels[idx];
            if let Some(ref vdl2) = p.vdl2 {
                vdl2.try_feed_iq(iq);
            }
            let demod_out = p.demod.process(iq);
            if publish_metrics {
                pending_metrics.push((idx, demod_out.signal_db, demod_out.snr_db, demod_out.squelch_open));
            }

            if let Some(ref bridge) = p.acars_bridge {
                bridge.try_feed_audio(&demod_out.raw_audio_f32);
            } else if let Some(ref mut acars) = p.acars {
                for msg in acars.feed_audio(&demod_out.raw_audio_f32, demod_out.signal_db) {
                    state.publish_aviation_msg(msg);
                }
            }

            if let Some(ref dtx) = p.diversity_tx {
                let _ = dtx.try_send(DiversityAudioFrame {
                    device_id: dev_cfg.id.clone(),
                    audio_f32: demod_out.audio_f32.clone(),
                    raw_audio_f32: demod_out.raw_audio_f32.clone(),
                    signal_db: demod_out.signal_db,
                    snr_db: demod_out.snr_db,
                    squelch_open: demod_out.squelch_open,
                });
            }

            if let Some(ref tx) = p.stream_tx {
                if tx.receiver_count() > 0 {
                    let _ = tx.send(demod_out.audio_f32.clone());
                }
            }

            if let Some(ref mut rec) = p.recorder {
                if let Some(pending) =
                    rec.feed_with_snr(&demod_out.raw_audio_f32, demod_out.squelch_open, demod_out.snr_db)
                {
                    // Async background WAV encode + disk write + optional STT (ZERO blocking I/O on DSP thread!)
                    let state_bg = Arc::clone(&state);
                    let run_stt = p.cfg.stt_enabled && state.stt_client.is_enabled();
                    let ch_id = p.cfg.id.clone();
                    let ch_name = p.cfg.name.clone();
                    let freq_hz = p.cfg.freq_hz;
                    let custom_base = p.cfg.stt_prompt.clone();
                    let ended_at = pending.ended_at;

                    let live_codec: Option<String> = {
                        let srv = &state.config.read().server;
                        if srv.auto_compress_enabled && srv.auto_compress_min_age_hours == 0 {
                            Some(srv.auto_compress_codec.clone())
                        } else {
                            None
                        }
                    };

                    rt_handle.spawn(async move {
                        if pending.is_likely_static() {
                            tracing::debug!(channel = %ch_id, "Dropped continuous static/carrier clip before WAV persist");
                            return;
                        }
                        if !arbitrate_diversity(&state_bg, &pending).await {
                            tracing::info!(
                                device = %pending.entry.device_id,
                                channel = %ch_id,
                                freq_mhz = format!("{:.3}", freq_hz as f64 / 1e6),
                                avg_snr_db = format!("{:.1}", pending.avg_snr_db),
                                "Multi-SDR diversity dropped weaker duplicate transmission"
                            );
                            return;
                        }
                        let res = tokio::task::spawn_blocking(move || {
                            pending
                                .persist_with_codec(live_codec.as_deref())
                                .map(Some)
                        })
                        .await;
                        let (entry, wav, disk_len) = match res {
                            Ok(Ok(Some(triple))) => triple,
                            Ok(Ok(None)) => {
                                tracing::debug!(channel = %ch_id, "Dropped continuous static/carrier clip before WAV persist");
                                return;
                            }
                            Ok(Err(e)) => {
                                tracing::error!(channel = %ch_id, "Async recording persist error: {e:#}");
                                return;
                            }
                            Err(e) => {
                                tracing::error!(channel = %ch_id, "Async recording task join error: {e:#}");
                                return;
                            }
                        };
                        let wav_len = disk_len;
                        if let Err(e) = state_bg.db.insert_recording(&entry, wav_len) {
                            tracing::warn!(channel = %ch_id, "SQLite insert_recording failed: {e:#}");
                        }
                        let (used_after, rec_dir_s, max_bytes) = {
                            let mut used = state_bg.disk_used_bytes.write();
                            *used = used.saturating_add(wav_len);
                            *state_bg.disk_file_count.write() += 1;
                            let s = &state_bg.config.read().server;
                            (
                                *used,
                                state_bg.active_recordings_dir.to_string_lossy().to_string(),
                                s.max_recordings_mb.saturating_mul(1024 * 1024),
                            )
                        };
                        if max_bytes > 0 && used_after > max_bytes {
                            let db_p = Arc::clone(&state_bg.db);
                            let st_p = Arc::clone(&state_bg);
                            tokio::task::spawn_blocking(move || {
                                if let Err(e) = db_p.prune_oldest_indexed(
                                    std::path::Path::new(&rec_dir_s),
                                    &st_p.disk_used_bytes,
                                    &st_p.disk_file_count,
                                    max_bytes,
                                ) {
                                    tracing::warn!("Indexed FIFO disk prune error: {e:#}");
                                }
                            });
                        }
                        {
                            let mut q = state_bg.recordings.write();
                            if q.len() >= 500 {
                                q.pop_back();
                            }
                            q.push_front(entry.clone());
                        }
                        let _ = state_bg.recording_tx.send(entry.clone());

                        if run_stt {
                            let stt = Arc::clone(&state_bg.stt_client);
                            let dynamic_prompt = build_contextual_atc_prompt(
                                &state_bg,
                                &ch_id,
                                &ch_name,
                                custom_base.as_deref(),
                            );
                            let rec_id = entry.id.clone();
                            let audio_url = format!("/api/recordings/{}", entry.file_name);
                            match stt
                                .transcribe_wav(
                                    wav,
                                    &ch_id,
                                    &ch_name,
                                    freq_hz,
                                    entry.duration_secs,
                                    ended_at,
                                    Some(rec_id.clone()),
                                    Some(audio_url),
                                    Some(dynamic_prompt.as_str()),
                                )
                                .await
                            {
                                Ok(mut tr) if !is_junk_transcript(&tr.text) => {
                                    if state_bg.llm_client.is_enabled() {
                                        let recent_ctx = build_recent_freq_context(&state_bg, &ch_id);
                                        match state_bg
                                            .llm_client
                                            .enrich_atc(&ch_name, &tr.text, &recent_ctx)
                                            .await
                                        {
                                            Ok(enr) => {
                                                if let Some(ref trace) = enr.trace {
                                                    let _ = state_bg.db.insert_llm_log(
                                                        tr.recording_id.as_deref(),
                                                        Some(&tr.id),
                                                        &ch_id,
                                                        &ch_name,
                                                        trace,
                                                    );
                                                }
                                                tr.flight = enr.flight;
                                                tr.text = enr.text;
                                            }
                                            Err(e) => {
                                                tracing::warn!(channel = %ch_id, "LLM enrich failed: {e:#}");
                                            }
                                        }
                                    }
                                    if is_junk_transcript(&tr.text) {
                                        return;
                                    }
                                    if tr.flight.is_none() {
                                        tr.flight = extract_offline_callsigns(&tr.text);
                                    }
                                    if let Some(r) = state_bg
                                        .recordings
                                        .write()
                                        .iter_mut()
                                        .find(|r| r.id == rec_id)
                                    {
                                        r.transcript = Some(tr.text.clone());
                                    }
                                    if let Ok(valid_url) = state_bg
                                        .db
                                        .insert_transcript(&tr, &state_bg.active_recordings_dir)
                                    {
                                        tr.audio_url = valid_url;
                                    }
                                    let mut tq = state_bg.transcripts.write();
                                    if tq.len() >= 500 {
                                        tq.pop_back();
                                    }
                                    tq.push_front(tr.clone());
                                    let _ = state_bg.transcript_tx.send(tr);
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    tracing::warn!(channel = %ch_id, "ATC STT request failed: {e:#}");
                                }
                            }
                        }
                    });
                }
            }
        }
        if !pending_metrics.is_empty() {
            let mut m = state.channel_metrics.write();
            for (idx, sig, snr, open) in pending_metrics {
                let id = &pinned_rt[idx].cfg.id;
                if let Some(slot) = m.get_mut(id) {
                    *slot = (sig, snr, open);
                } else {
                    m.insert(id.clone(), (sig, snr, open));
                }
            }
        }

        // Dispatch auto-discovered channel outputs & retire quiet ones
        let auto_base = pinned_rt.len();
        let mut keep_flags = vec![true; auto_channels.len()];
        for (i, a) in auto_channels.iter_mut().enumerate() {
            if auto_base + i >= out.channels.len() {
                break;
            }
            let iq = &out.channels[auto_base + i];
            let demod_out = a.demod.process(iq);
            if demod_out.squelch_open {
                a.last_active = Instant::now();
            }
            let pending_opt = a
                .recorder
                .feed_with_snr(&demod_out.raw_audio_f32, demod_out.squelch_open, demod_out.snr_db)
                .or_else(|| if a.evicted { a.recorder.flush() } else { None });
            if let Some(pending) = pending_opt {
                let state_bg = Arc::clone(&state);
                let run_stt = dev_cfg.auto_scan_stt && state.stt_client.is_enabled();
                let ch_id = a.id.clone();
                let ch_name = a.name.clone();
                let freq_hz = a.freq_hz;
                let ended_at = pending.ended_at;

                let live_codec: Option<String> = {
                    let srv = &state.config.read().server;
                    if srv.auto_compress_enabled && srv.auto_compress_min_age_hours == 0 {
                        Some(srv.auto_compress_codec.clone())
                    } else {
                        None
                    }
                };

                rt_handle.spawn(async move {
                    if pending.is_likely_static() {
                        return;
                    }
                    if !arbitrate_diversity(&state_bg, &pending).await {
                        tracing::debug!(
                            device = %pending.entry.device_id,
                            channel = %ch_id,
                            freq_mhz = format!("{:.3}", freq_hz as f64 / 1e6),
                            avg_snr_db = format!("{:.1}", pending.avg_snr_db),
                            "Multi-SDR diversity dropped weaker auto-scan duplicate"
                        );
                        return;
                    }
                    let res = tokio::task::spawn_blocking(move || {
                        pending
                            .persist_with_codec(live_codec.as_deref())
                            .map(Some)
                    })
                    .await;
                    let (entry, wav, disk_len) = match res {
                        Ok(Ok(Some(triple))) => triple,
                        _ => return,
                    };
                    let wav_len = disk_len;
                    if let Err(e) = state_bg.db.insert_recording(&entry, wav_len) {
                        tracing::warn!(channel = %ch_id, "SQLite insert_recording failed: {e:#}");
                    }
                    let (used_after, rec_dir_s, max_bytes) = {
                        let mut used = state_bg.disk_used_bytes.write();
                        *used = used.saturating_add(wav_len);
                        *state_bg.disk_file_count.write() += 1;
                        let s = &state_bg.config.read().server;
                        (
                            *used,
                            state_bg.active_recordings_dir.to_string_lossy().to_string(),
                            s.max_recordings_mb.saturating_mul(1024 * 1024),
                        )
                    };
                    if max_bytes > 0 && used_after > max_bytes {
                        let db_p = Arc::clone(&state_bg.db);
                        let st_p = Arc::clone(&state_bg);
                        tokio::task::spawn_blocking(move || {
                            if let Err(e) = db_p.prune_oldest_indexed(
                                std::path::Path::new(&rec_dir_s),
                                &st_p.disk_used_bytes,
                                &st_p.disk_file_count,
                                max_bytes,
                            ) {
                                tracing::warn!("Indexed FIFO disk prune error: {e:#}");
                            }
                        });
                    }
                    {
                        let mut q = state_bg.recordings.write();
                        if q.len() >= 500 {
                            q.pop_back();
                        }
                        q.push_front(entry.clone());
                    }
                    let _ = state_bg.recording_tx.send(entry.clone());
                    let updated_sig = {
                        let mut dmap = state_bg.discovered.write();
                        dmap.get_mut(&ch_id).map(|sig| {
                            sig.recording_count += 1;
                            sig.last_seen = chrono::Utc::now();
                            sig.clone()
                        })
                    };
                    if let Some(sig) = updated_sig {
                        let _ = state_bg.discovered_tx.send(sig);
                    }

                    if run_stt && entry.duration_secs >= 1.8 {
                        let stt = Arc::clone(&state_bg.stt_client);
                        let rec_id = entry.id.clone();
                        let audio_url = format!("/api/recordings/{}", entry.file_name);
                        if let Ok(mut tr) = stt
                            .transcribe_wav(
                                wav,
                                &ch_id,
                                &ch_name,
                                freq_hz,
                                entry.duration_secs,
                                ended_at,
                                Some(rec_id.clone()),
                                Some(audio_url),
                                None,
                            )
                            .await
                        {
                            if !is_junk_transcript(&tr.text) {
                                if state_bg.llm_client.is_enabled() {
                                    let recent_ctx = build_recent_freq_context(&state_bg, &ch_id);
                                    if let Ok(enr) = state_bg
                                        .llm_client
                                        .enrich_atc(&ch_name, &tr.text, &recent_ctx)
                                        .await
                                    {
                                        if let Some(ref trace) = enr.trace {
                                            let _ = state_bg.db.insert_llm_log(
                                                tr.recording_id.as_deref(),
                                                Some(&tr.id),
                                                &ch_id,
                                                &ch_name,
                                                trace,
                                            );
                                        }
                                        tr.flight = enr.flight;
                                        tr.text = enr.text;
                                    }
                                }
                                if is_junk_transcript(&tr.text) {
                                    return;
                                }
                                if tr.flight.is_none() {
                                    tr.flight = extract_offline_callsigns(&tr.text);
                                }
                                if let Some(r) = state_bg
                                    .recordings
                                    .write()
                                    .iter_mut()
                                    .find(|r| r.id == rec_id)
                                {
                                    r.transcript = Some(tr.text.clone());
                                }
                                if let Ok(valid_url) = state_bg
                                    .db
                                    .insert_transcript(&tr, &state_bg.active_recordings_dir)
                                {
                                    tr.audio_url = valid_url;
                                }
                                let mut tq = state_bg.transcripts.write();
                                if tq.len() >= 500 {
                                    tq.pop_back();
                                }
                                tq.push_front(tr.clone());
                                let _ = state_bg.transcript_tx.send(tr);
                            }
                        }
                    }
                });
            }

            if a.evicted || a.last_active.elapsed() > Duration::from_secs(8) {
                keep_flags[i] = false;
                let closed_sig = {
                    let mut dmap = state.discovered.write();
                    dmap.get_mut(&a.id).map(|sig| {
                        sig.active = false;
                        sig.clone()
                    })
                };
                if let Some(sig) = closed_sig {
                    let _ = state.discovered_tx.send(sig);
                }
            }
        }
            // Dispatch live dynamic listener outputs using exact pre-block row count
            let base_idx = pinned_rt.len() + auto_count_this_block;
            if keep_flags.iter().any(|&k| !k) {
                let mut idx = 0usize;
                auto_channels.retain(|_| {
                    let k = keep_flags[idx];
                    idx += 1;
                    k
                });
            }
            if !pending_new_auto.is_empty() {
                auto_channels.extend(pending_new_auto);
            }
        for (i, l) in live_listeners.iter().enumerate() {
            if base_idx + i >= out.channels.len() {
                break;
            }
            let iq = &out.channels[base_idx + i];
            let lstate = listener_states.entry(l.id.clone()).or_insert_with(|| {
                ListenerDemodState {
                    mode: l.mode,
                    demod: ChannelDemodulator::new(l.mode, ch_rate, audio_rate, l.squelch_db),
                    cursor_sample: read_cursor,
                    last_time_offset: 0.0,
                    td_lp: Complex::new(0.0, 0.0),
                }
            });
            if lstate.mode != l.mode {
                lstate.mode = l.mode;
                lstate.demod = ChannelDemodulator::new(l.mode, ch_rate, audio_rate, l.squelch_db);
            }
            lstate.demod.set_squelch_db(l.squelch_db);
            lstate.demod.set_bandwidth_hz(l.bandwidth_hz);
            let off_hz = dev_cfg.baseband_offset_hz(l.rf_freq_hz);
            let residual_hz = off_hz - (off_hz / bin_hz).round() * bin_hz;
            lstate.demod.set_fine_offset_hz(if dev_cfg.invert_spectrum {
                -residual_hz
            } else {
                residual_hz
            });
            lstate.last_time_offset = 0.0;
            let demod_out = lstate.demod.process(iq);
            state.channel_metrics.write().insert(
                l.id.clone(),
                (demod_out.signal_db, demod_out.snr_db, demod_out.squelch_open),
            );
            let _ = l.audio_tx.send(demod_out.audio_f32);
        }

        // Dispatch time-shifted (rewind) dynamic listeners using lightweight time-domain NCO + boxcar
        // decimation (ZERO extra GPU 65k-pt FFTs, so Rewind never blows the 1.365 ms real-time budget!)
        let decim = (hop_size / 256).max(1);
        for l in &rewind_listeners {
            let lstate = listener_states.entry(l.id.clone()).or_insert_with(|| {
                let offset_samples =
                    (l.time_offset_secs as f64 * dev_cfg.sample_rate_hz as f64) as u64;
                ListenerDemodState {
                    mode: l.mode,
                    demod: ChannelDemodulator::new(l.mode, ch_rate, audio_rate, l.squelch_db),
                    cursor_sample: read_cursor.saturating_sub(offset_samples),
                    last_time_offset: l.time_offset_secs,
                    td_lp: Complex::new(0.0, 0.0),
                }
            });
            if (lstate.last_time_offset - l.time_offset_secs).abs() > 0.5 {
                let offset_samples =
                    (l.time_offset_secs as f64 * dev_cfg.sample_rate_hz as f64) as u64;
                lstate.cursor_sample = read_cursor.saturating_sub(offset_samples);
                lstate.last_time_offset = l.time_offset_secs;
                lstate.td_lp = Complex::new(0.0, 0.0);
            }
            if lstate.mode != l.mode {
                lstate.mode = l.mode;
                lstate.demod = ChannelDemodulator::new(l.mode, ch_rate, audio_rate, l.squelch_db);
                lstate.td_lp = Complex::new(0.0, 0.0);
            }
            lstate.demod.set_squelch_db(l.squelch_db);
            lstate.demod.set_bandwidth_hz(l.bandwidth_hz);
            lstate.demod.set_fine_offset_hz(0.0);

            if rb.read_window_cf32(lstate.cursor_sample, &mut rewind_block[..hop_size]) {
                let offset_hz = dev_cfg.baseband_offset_hz(l.rf_freq_hz);
                let iq = downconvert_single_channel_td(
                    &rewind_block[..hop_size],
                    dev_cfg.sample_rate_hz as f64,
                    offset_hz,
                    lstate.cursor_sample,
                    decim,
                    l.bandwidth_hz as f64,
                    dev_cfg.invert_spectrum,
                    &mut lstate.td_lp,
                );
                lstate.cursor_sample += hop_size as u64;
                let demod_out = lstate.demod.process(&iq);
                state.channel_metrics.write().insert(
                    l.id.clone(),
                    (demod_out.signal_db, demod_out.snr_db, demod_out.squelch_open),
                );
                let _ = l.audio_tx.send(demod_out.audio_f32);
            } else {
                // Resynchronize cursor if it fell behind the rolling ring buffer
                let offset_samples =
                    (l.time_offset_secs as f64 * dev_cfg.sample_rate_hz as f64) as u64;
                lstate.cursor_sample = read_cursor.saturating_sub(offset_samples);
            }
        }

        // Evict stale per-listener demodulator states to keep memory bounded over weeks of uptime
        if listener_states.len() > live_listeners.len() + rewind_listeners.len() {
            let active = state.listeners.read();
            listener_states.retain(|id, _| active.contains_key(id));
        }
    }
}

/// Capture & demodulate a historical slice (up to 12s) directly from a device's live wideband IQ
/// ring buffer, save it to disk/SQLite, and broadcast it to the Recordings feed.
pub fn capture_from_ringbuffer(
    state: &Arc<OpenAirwaveState>,
    device_id: &str,
    freq_hz: i64,
    mode: DemodMode,
    age_secs: f32,
    duration_secs: f32,
    bandwidth_hz: u32,
) -> Result<RecordingEntry> {
    if mode.is_digital() {
        anyhow::bail!("Digital modes cannot be captured as audio clips");
    }
    if !age_secs.is_finite() || !duration_secs.is_finite() {
        anyhow::bail!("Invalid age or duration");
    }
    let dev = state
        .devices
        .read()
        .get(device_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Device not found: {device_id}"))?;
    let dev_cfg = dev.config.clone();
    let half_sr = (dev_cfg.sample_rate_hz as u64) / 2;
    if freq_hz.abs_diff(dev_cfg.center_freq_hz) > half_sr {
        anyhow::bail!("Requested frequency is outside the active SDR passband");
    }

    let rb = dev
        .sdr
        .lock()
        .as_ref()
        .map(|s| Arc::clone(&s.ring_buffer))
        .ok_or_else(|| anyhow::anyhow!("Wideband IQ ring buffer is not available on OAW-Link remote device '{device_id}'"))?;
    let avail = rb.available_seconds();
    if avail < 1.6 {
        anyhow::bail!("Ring buffer not ready yet");
    }
    let sr = dev_cfg.sample_rate_hz as f64;
    let max_age = (avail - 0.6).max(1.0);
    let clamped_age = age_secs.clamp(1.0, max_age);
    let max_dur = clamped_age.min(12.0);
    let min_dur = 1.0f32.min(max_dur);
    let clamped_dur = duration_secs.clamp(min_dur, max_dur);
    let total_written = rb.total_written();
    let start_sample = total_written.saturating_sub((clamped_age as f64 * sr) as u64);
    let num_samples = ((clamped_dur as f64 * sr) as u64).min(total_written.saturating_sub(start_sample));
    let hop_size = (openairwave_dsp::select_fft_size(dev_cfg.sample_rate_hz) / 2).max(512);
    if num_samples < hop_size as u64 {
        anyhow::bail!("Requested IQ window too short");
    }

    let (audio_rate, live_codec, matched_ch) = {
        let cfg = state.config.read();
        let codec = if cfg.server.auto_compress_enabled && cfg.server.auto_compress_min_age_hours == 0 {
            Some(cfg.server.auto_compress_codec.clone())
        } else {
            None
        };
        let ch = cfg
            .channels
            .iter()
            .find(|c| c.device_id == device_id && (c.freq_hz - freq_hz).abs() <= 12_500)
            .map(|c| (c.id.clone(), c.name.clone()));
        (cfg.dsp.audio_sample_rate, codec, ch)
    };
    let decim = (hop_size / 256).max(1);
    let ch_rate = sr / decim as f64;
    let mut demod = ChannelDemodulator::new(mode, ch_rate, audio_rate as f64, -120.0);
    demod.set_bandwidth_hz(bandwidth_hz.clamp(4_000, 200_000));
    let offset_hz = dev_cfg.baseband_offset_hz(freq_hz);
    let mut td_lp = Complex::new(0.0f32, 0.0);
    let mut block = vec![Complex::new(0.0f32, 0.0); hop_size];
    let mut pcm = Vec::with_capacity((clamped_dur * audio_rate as f32) as usize + 4096);

    let mut cur = start_sample;
    let end_sample = start_sample + num_samples;
    while cur + hop_size as u64 <= end_sample {
        if !rb.read_window_cf32(cur, &mut block) {
            break;
        }
        let iq = downconvert_single_channel_td(
            &block,
            sr,
            offset_hz,
            cur,
            decim,
            bandwidth_hz as f64,
            dev_cfg.invert_spectrum,
            &mut td_lp,
        );
        let out = demod.process(&iq);
        pcm.extend_from_slice(&out.raw_audio_f32);
        cur += hop_size as u64;
    }

    let actual_dur = pcm.len() as f32 / audio_rate.max(1) as f32;
    if actual_dur < 0.5 {
        anyhow::bail!("Captured audio window was empty or evicted from ring buffer");
    }

    let (ch_id, ch_name) = matched_ch.unwrap_or_else(|| {
        (
            format!("capture-{freq_hz}"),
            format!("CAP {:.3}", freq_hz as f64 / 1e6),
        )
    });
    let started_at = chrono::Utc::now()
        - chrono::Duration::milliseconds((clamped_age * 1000.0) as i64);
    let ended_at = started_at + chrono::Duration::milliseconds((actual_dur * 1000.0) as i64);
    let id = uuid::Uuid::new_v4().to_string();
    let rel_dir = started_at.format("%Y/%m/%d/%H/%M").to_string();
    let short_id = &id[..8];
    let safe_ch_id: String = ch_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let file_name = format!(
        "{}/{}_{}_{:.3}MHz_{}.wav",
        rel_dir,
        started_at.format("%Y%m%d_%H%M%S"),
        safe_ch_id,
        freq_hz as f64 / 1e6,
        short_id
    );
    let pending = openairwave_stream::PendingRecording {
        entry: RecordingEntry {
            id,
            channel_id: ch_id,
            channel_name: ch_name,
            device_id: device_id.to_string(),
            freq_hz,
            mode,
            started_at,
            duration_secs: actual_dur,
            file_name,
            transcript: None,
        },
        ended_at,
        sample_rate: audio_rate,
        recordings_dir: state.active_recordings_dir.clone(),
        samples: pcm,
        avg_snr_db: 0.0,
    };

    let (entry, _wav, disk_len) = pending.persist_with_codec(live_codec.as_deref())?;
    if let Err(e) = state.db.insert_recording(&entry, disk_len) {
        let _ = std::fs::remove_file(state.active_recordings_dir.join(&entry.file_name));
        return Err(e);
    }
    let (used_after, max_bytes) = {
        let mut used = state.disk_used_bytes.write();
        *used = used.saturating_add(disk_len);
        *state.disk_file_count.write() += 1;
        let max_mb = state.config.read().server.max_recordings_mb;
        (*used, max_mb.saturating_mul(1024 * 1024))
    };
    if max_bytes > 0 && used_after > max_bytes {
        if let Err(e) = state.db.prune_oldest_indexed(
            &state.active_recordings_dir,
            &state.disk_used_bytes,
            &state.disk_file_count,
            max_bytes,
        ) {
            tracing::warn!("Capture FIFO disk prune error: {e:#}");
        }
    }
    {
        let mut q = state.recordings.write();
        if q.len() >= 500 {
            q.pop_back();
        }
        q.push_front(entry.clone());
    }
    let _ = state.recording_tx.send(entry.clone());
    Ok(entry)
}

/// Offline zero-latency callsign extractor fallback (so `Flights` works even without an LLM API key).
/// Extracts explicit ICAO codes (`UAL0179`, `BAW0197`) and common telephony prefixes + digits,
/// Extract standard ICAO flight callsigns offline from transcript text (no forced fuzzy rewriting).
fn extract_offline_callsigns(text: &str) -> Option<String> {
    let mut found: Vec<String> = Vec::new();
    for tok in text.split(|c: char| !c.is_ascii_alphanumeric()) {
        let up = tok.to_ascii_uppercase();
        if openairwave_stt::is_valid_icao_callsign(&up) && !found.contains(&up) {
            found.push(up);
        }
    }
    if found.is_empty() {
        None
    } else {
        found.sort();
        found.dedup();
        Some(found.join(","))
    }
}

/// Lightweight phase-continuous time-domain NCO + boxcar decimator for Rewind listeners.
/// Runs in ~0.1 ms on CPU without touching the GPU, protecting the 1.365 ms real-time live budget.
fn downconvert_single_channel_td(
    wideband: &[Complex<f32>],
    sample_rate_hz: f64,
    offset_hz: f64,
    start_sample: u64,
    decim: usize,
    bandwidth_hz: f64,
    invert_spectrum: bool,
    lp: &mut Complex<f32>,
) -> Vec<Complex<f32>> {
    let d = decim.max(1);
    let out_len = wideband.len() / d;
    let mut out = Vec::with_capacity(out_len);
    let w = -2.0 * std::f64::consts::PI * offset_hz / sample_rate_hz.max(1.0);
    let phase0 = (w * (start_sample as f64)).rem_euclid(2.0 * std::f64::consts::PI);
    let mut osc = Complex::new(phase0.cos() as f32, phase0.sin() as f32);
    let rot = Complex::new(w.cos() as f32, w.sin() as f32);
    let inv_d = 1.0 / d as f32;
    let ch_rate = sample_rate_hz / d as f64;
    let cutoff = (bandwidth_hz * 0.5).clamp(2_500.0, ch_rate * 0.45);
    let rc = 1.0 / (2.0 * std::f64::consts::PI * cutoff);
    let dt = 1.0 / ch_rate.max(1.0);
    let alpha = (dt / (rc + dt)).clamp(0.02, 1.0) as f32;

    for chunk in wideband.chunks_exact(d) {
        let mut acc = Complex::new(0.0f32, 0.0f32);
        for &s in chunk {
            acc += s * osc;
            osc *= rot;
        }
        let norm = (osc.re * osc.re + osc.im * osc.im).sqrt().max(1e-6);
        osc = Complex::new(osc.re / norm, osc.im / norm);
        let mut y = acc * inv_d;
        if invert_spectrum {
            y = y.conj();
        }
        *lp += (y - *lp) * alpha;
        out.push(*lp);
    }
    out
}

fn sideband_code(mode: DemodMode) -> u32 {
    match mode {
        DemodMode::Usb => 1,
        DemodMode::Lsb => 2,
        _ => 0,
    }
}

/// Build concise recent dialogue context (last 3 transmissions on the SAME frequency within 60s)
/// plus live nearby ADS-B callsigns so the LLM flight decoder can ground garbled callsigns
/// (e.g. matching "Speedbird 0197" to exact live ADS-B `BAW0197`) and link pilot readbacks.
fn build_recent_freq_context(state: &OpenAirwaveState, channel_id: &str) -> String {
    let now = chrono::Utc::now();
    let mut lines: Vec<String> = Vec::new();
    // 1. Dynamic local ATC frequency directory (so LLM snaps 1-digit handoff frequency slips like 122.355 -> 122.375)
    {
        let cfg = state.config.read();
        let freqs: Vec<String> = cfg
            .channels
            .iter()
            .filter(|c| !c.mode.is_digital())
            .map(|c| format!("{} {:.3}", c.name, c.freq_hz as f64 / 1e6))
            .collect();
        if !freqs.is_empty() {
            lines.push(format!("Local ATC frequencies: {}", freqs.join(", ")));
        }
    }
    // 2. Live nearby ADS-B callsigns (prioritize closest aircraft first, cap at 64 to avoid alphabetical bias)
    {
        let fresh = state
            .adsb_updated_at
            .read()
            .map(|t| t.elapsed() <= Duration::from_secs(60))
            .unwrap_or(false);
        if fresh {
            let (slat, slon) = {
                let cfg = state.config.read();
                (cfg.adsb.station_lat, cfg.adsb.station_lon)
            };
            let adsb = state.adsb_aircraft.read();
            if !adsb.is_empty() {
                let mut entries: Vec<(&str, f64)> = adsb
                    .iter()
                    .filter(|(k, _)| !k.starts_with('#'))
                    .map(|(k, v)| {
                        let d2 = match (slat, slon, v.lat, v.lon) {
                            (Some(la0), Some(lo0), Some(la1), Some(lo1)) => {
                                let dla = la1 - la0;
                                let dlo = (lo1 - lo0) * la0.to_radians().cos();
                                dla * dla + dlo * dlo
                            }
                            _ => f64::INFINITY,
                        };
                        (k.as_str(), d2)
                    })
                    .collect();
                entries.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(b.0)));
                entries.truncate(64);
                let flights: Vec<&str> = entries.into_iter().map(|(k, _)| k).collect();
                lines.push(format!("Nearby live ADS-B callsigns: {}", flights.join(", ")));
            }
        }
    }
    // 3. Recent cross-frequency terminal flights (last 3 min) + same-frequency dialogue (last 60s)
    let trs = state.transcripts.read();
    let mut cross_flts: Vec<String> = Vec::new();
    let mut recent: Vec<String> = Vec::new();
    for t in trs.iter() {
        let age = (now - t.timestamp).num_seconds();
        if age <= 180 {
            if let Some(ref f) = t.flight {
                for part in f.split(',') {
                    let s = part.trim();
                    if !s.is_empty() && !cross_flts.iter().any(|x| x == s) && cross_flts.len() < 16 {
                        cross_flts.push(s.to_string());
                    }
                }
            }
        }
        if t.channel_id == channel_id && age <= 60 && recent.len() < 3 {
            let flt = t.flight.as_deref().unwrap_or("unknown");
            recent.push(format!("[flight={flt}] {}", t.text));
        }
    }
    if !cross_flts.is_empty() {
        lines.push(format!("Recent active flights (3m): {}", cross_flts.join(", ")));
    }
    recent.reverse();
    lines.extend(recent);
    lines.join("\n")
}

/// Filter out Whisper silence hallucinations so they never pollute the UI or rolling context.
fn strip_speaker_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        if let Some(close) = rest[open..].find(']') {
            let tag = &rest[open + 1..open + close];
            let is_spk = tag == "ATC"
                || tag == "ACFT"
                || (tag.starts_with('S') && tag.len() >= 2 && tag[1..].bytes().all(|b| b.is_ascii_digit()));
            if is_spk {
                rest = &rest[open + close + 1..];
                continue;
            }
        }
        out.push('[');
        rest = &rest[open + 1..];
    }
    out.push_str(rest);
    out
}

fn is_junk_transcript(text: &str) -> bool {
    let stripped = strip_speaker_tags(text);
    let s = stripped.trim();
    if s.chars().count() < 2 || s.chars().all(|c| c.is_ascii_punctuation() || c.is_whitespace()) {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "thank you." | "thank you" | "thanks." | "the end" | "you" | "bye."
    ) {
        return true;
    }
    // Filter well-known non-aviation ASR static hallucinations (YouTube subtitles)
    for pat in [
        "thank you for watching",
        "thanks for watching",
        "please subscribe",
        "谢谢观看",
        "感谢观看",
        "请订阅",
        "字幕由",
    ] {
        if lower.contains(pat) || s.contains(pat) {
            return true;
        }
    }
    // Filter severe ASR repetition loops (same 2+ char segment repeated 4+ times consecutively)
    let segs: Vec<&str> = s
        .split(|c: char| matches!(c, '，' | '。' | ',' | '.' | ' ' | '、'))
        .map(str::trim)
        .filter(|p| p.chars().count() >= 2)
        .collect();
    if segs.len() >= 4 {
        let mut run = 1usize;
        for w in segs.windows(2) {
            if w[0] == w[1] {
                run += 1;
                if run >= 4 {
                    return true;
                }
            } else {
                run = 1;
            }
        }
    }
    false
}

/// Build a rich, context-aware Whisper prompt combining:
/// 1. Channel-specific ATC phraseology (Tower / Approach / Ground / Delivery / Apron)
/// 2. Chinese aviation phonetic callsigns & numbers (洞/幺/两/拐, 白鹭/国航/东方/南方)
/// 3. Active flight callsigns decoded live via ACARS / VDL2
/// 4. Rolling last 2 transmissions on this SAME frequency (enables accurate pilot readback!)
fn build_contextual_atc_prompt(
    state: &OpenAirwaveState,
    channel_id: &str,
    _channel_name: &str,
    custom_base: Option<&str>,
) -> String {
    let mut parts: Vec<String> = Vec::new();

    if let Some(base) = custom_base.filter(|s| !s.is_empty()) {
        parts.push(base.to_string());
    } else {
        let default_p = state.stt_client.config().default_prompt;
        if !default_p.is_empty() {
            parts.push(default_p);
        }
    }

    // Inject active flights from ACARS / VDL2 decoded within the last 15 minutes
    let now = chrono::Utc::now();
    let mut active_flights: Vec<String> = Vec::new();
    {
        let av = state.aviation_msgs.read();
        for m in av.iter().take(40) {
            if (now - m.timestamp).num_seconds() > 900 {
                break;
            }
            if let Some(ref flt) = m.flight {
                if !flt.is_empty() && !active_flights.contains(flt) {
                    active_flights.push(flt.clone());
                    if active_flights.len() >= 6 {
                        break;
                    }
                }
            }
        }
    }
    if !active_flights.is_empty() {
        parts.push(format!("Active flights: {}", active_flights.join(" ")));
    }

    // Inject rolling dialogue context (last 2 transcripts on the SAME frequency within 90s)
    let mut recent_ctx: Vec<String> = Vec::new();
    {
        let trs = state.transcripts.read();
        for t in trs.iter() {
            if t.channel_id == channel_id && (now - t.timestamp).num_seconds() <= 90 {
                recent_ctx.push(t.text.clone());
                if recent_ctx.len() >= 2 {
                    break;
                }
            }
        }
    }
    if !recent_ctx.is_empty() {
        recent_ctx.reverse();
        parts.push(format!("Recent: {}", recent_ctx.join(" / ")));
    }

    // Keep prompt within Whisper's 224-token prompt window while ALWAYS preserving `parts[0]`
    // (the channel's custom `stt_prompt` / hotwords / language lock) intact at the front!
    let mut out = String::new();
    for part in parts {
        if out.is_empty() {
            out = part;
        } else {
            let candidate = format!("{out} | {part}");
            if candidate.chars().count() <= 280 {
                out = candidate;
            } else {
                let used = out.chars().count() + 3;
                if used < 280 {
                    let rem = 280 - used;
                    let tail: String = part.chars().take(rem).collect();
                    if !tail.is_empty() {
                        out.push_str(" | ");
                        out.push_str(&tail);
                    }
                }
                break;
            }
        }
    }
    out
}

/// Merge one or more `dump1090` / `readsb` `aircraft.json` payloads `(source_idx, payload, static_age_secs)`
/// by 24-bit ICAO transponder `hex`, combining callsigns, squawks, altitudes, and freshest GPS fixes (`seen_pos`).
fn merge_adsb_feeds(feeds: &[(usize, serde_json::Value, f64)]) -> HashMap<String, AdsbAircraft> {
    struct MergedObs {
        hex: String,
        flight: Option<(String, f64)>,
        alt_baro: Option<(i32, f64)>,
        gs: Option<(f32, f64)>,
        track: Option<(f32, f64)>,
        pos: Option<(f64, f64, f64)>,
        squawk: Option<(String, f64)>,
        best_seen: f64,
    }

    let mut by_hex: HashMap<String, MergedObs> = HashMap::new();
    for (src_idx, val, static_age) in feeds {
        if *static_age > 60.0 {
            continue;
        }
        let Some(arr) = val.get("aircraft").and_then(|a| a.as_array()) else {
            continue;
        };
        for (item_idx, item) in arr.iter().enumerate() {
            let raw_seen = item
                .get("seen")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                .max(0.0);
            let eff_seen = raw_seen + *static_age;
            if !eff_seen.is_finite() || eff_seen > 60.0 {
                continue;
            }
            let hex = item
                .get("hex")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_uppercase())
                .unwrap_or_default();
            let flt = item
                .get("flight")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_uppercase())
                .filter(|s| !s.is_empty());

            let group_key = if !hex.is_empty() {
                hex.clone()
            } else if let Some(ref f) = flt {
                format!("FLT:{f}")
            } else {
                format!("ANON:{src_idx}:{item_idx}")
            };

            let entry = by_hex.entry(group_key).or_insert_with(|| MergedObs {
                hex: hex.clone(),
                flight: None,
                alt_baro: None,
                gs: None,
                track: None,
                pos: None,
                squawk: None,
                best_seen: eff_seen,
            });
            if entry.hex.is_empty() && !hex.is_empty() {
                entry.hex = hex;
            }
            if eff_seen < entry.best_seen {
                entry.best_seen = eff_seen;
            }
            if let Some(f) = flt {
                if entry.flight.as_ref().map(|(_, age)| eff_seen < *age).unwrap_or(true) {
                    entry.flight = Some((f, eff_seen));
                }
            }
            let alt_opt = item.get("alt_baro").and_then(|v| {
                v.as_i64()
                    .map(|n| n as i32)
                    .or_else(|| {
                        v.as_f64()
                            .filter(|f| f.is_finite())
                            .map(|f| f.round() as i32)
                    })
                    .or_else(|| if v.as_str() == Some("ground") { Some(0) } else { None })
            });
            if let Some(alt) = alt_opt {
                if entry.alt_baro.map(|(_, age)| eff_seen < age).unwrap_or(true) {
                    entry.alt_baro = Some((alt, eff_seen));
                }
            }
            if let Some(gs) = item
                .get("gs")
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite())
                .map(|v| v as f32)
            {
                if entry.gs.map(|(_, age)| eff_seen < age).unwrap_or(true) {
                    entry.gs = Some((gs, eff_seen));
                }
            }
            if let Some(trk) = item
                .get("track")
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite())
                .map(|v| v as f32)
            {
                if entry.track.map(|(_, age)| eff_seen < age).unwrap_or(true) {
                    entry.track = Some((trk, eff_seen));
                }
            }
            if let Some(sq) = item
                .get("squawk")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                if entry.squawk.as_ref().map(|(_, age)| eff_seen < *age).unwrap_or(true) {
                    entry.squawk = Some((sq, eff_seen));
                }
            }
            if let (Some(lat), Some(lon)) = (
                item.get("lat").and_then(|v| v.as_f64()),
                item.get("lon").and_then(|v| v.as_f64()),
            ) {
                if lat.is_finite()
                    && lon.is_finite()
                    && (-90.0..=90.0).contains(&lat)
                    && (-180.0..=180.0).contains(&lon)
                {
                    let raw_seen_pos = item
                        .get("seen_pos")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(raw_seen)
                        .max(0.0);
                    let eff_seen_pos = raw_seen_pos + *static_age;
                    if eff_seen_pos.is_finite() && eff_seen_pos <= 60.0 {
                        if entry.pos.map(|(_, _, age)| eff_seen_pos < age).unwrap_or(true) {
                            entry.pos = Some((lat, lon, eff_seen_pos));
                        }
                    }
                }
            }
        }
    }

    let mut ranked: HashMap<String, (f64, AdsbAircraft)> = HashMap::new();
    for m in by_hex.into_values() {
        let (key, flight_str) = if let Some((flt, _)) = m.flight {
            (flt.clone(), flt)
        } else if m.pos.is_some() && !m.hex.is_empty() {
            let tag = format!("#{}", m.hex);
            (tag.clone(), tag)
        } else {
            continue;
        };
        let ac = AdsbAircraft {
            hex: m.hex,
            flight: flight_str,
            alt_baro: m.alt_baro.map(|(v, _)| v),
            gs: m.gs.map(|(v, _)| v),
            track: m.track.map(|(v, _)| v),
            lat: m.pos.map(|(la, _, _)| la),
            lon: m.pos.map(|(_, lo, _)| lo),
            squawk: m.squawk.map(|(v, _)| v),
        };
        let replace = match ranked.get(&key) {
            None => true,
            Some((prev_seen, prev_ac)) => {
                (ac.lat.is_some() && prev_ac.lat.is_none())
                    || (ac.lat.is_some() == prev_ac.lat.is_some() && m.best_seen < *prev_seen)
            }
        };
        if replace {
            ranked.insert(key, (m.best_seen, ac));
        }
    }
    ranked.into_iter().map(|(k, (_, ac))| (k, ac)).collect()
}

/// Returns `true` ONLY when another running SDR in the SAME user-configured `diversity_parent_id`
/// family covers `freq_hz` (never implicitly merges standalone independent SDRs).
fn has_sibling_sdr_on_freq(state: &OpenAirwaveState, device_id: &str, freq_hz: i64) -> bool {
    let devs = state.devices.read();
    if devs.len() < 2 {
        return false;
    }
    let Some(me) = devs.get(device_id) else {
        return false;
    };
    fn family_root<'a>(
        rt: &'a DeviceRuntime,
        devs: &HashMap<String, Arc<DeviceRuntime>>,
    ) -> &'a str {
        rt.config
            .diversity_parent()
            .filter(|pid| {
                devs.get(*pid)
                    .map(|p| p.config.diversity_parent().is_none())
                    .unwrap_or(false)
            })
            .unwrap_or(rt.config.id.as_str())
    }
    let my_root = family_root(me, &devs);
    devs.iter().any(|(id, rt)| {
        if id == device_id {
            return false;
        }
        family_root(rt, &devs) == my_root && rt.config.covers_rf_freq_hz(freq_hz, 10_000)
    })
}

/// Pure selection-diversity comparator: returns `true` if `mine` is the highest-SNR transmission
/// among all overlapping claims from other SDR devices on the same frequency bucket.
fn diversity_is_winner(claims: &[DiversityClaim], mine: &DiversityClaim) -> bool {
    for other in claims {
        if other.id == mine.id || other.device_id == mine.device_id {
            continue;
        }
        if (other.freq_bucket - mine.freq_bucket).abs() > 1 {
            continue;
        }
        let overlap_start = mine.started_at.max(other.started_at);
        let overlap_end = mine.ended_at.min(other.ended_at);
        let overlap_secs = (overlap_end - overlap_start).num_milliseconds() as f64 / 1000.0;
        let start_delta_secs = (mine.started_at - other.started_at).num_milliseconds().abs() as f64 / 1000.0;
        if overlap_secs >= 0.25 || (overlap_secs > 0.0 && start_delta_secs <= 1.5) {
            if other.avg_snr_db > mine.avg_snr_db + 0.05
                || ((other.avg_snr_db - mine.avg_snr_db).abs() <= 0.05 && other.id < mine.id)
            {
                return false;
            }
        }
    }
    true
}

/// Multi-SDR same-frequency selection diversity arbitrator.
/// Fast-paths with 0ms delay when only one running SDR covers `pending.entry.freq_hz`.
async fn arbitrate_diversity(
    state: &OpenAirwaveState,
    pending: &openairwave_stream::PendingRecording,
) -> bool {
    if !has_sibling_sdr_on_freq(state, &pending.entry.device_id, pending.entry.freq_hz) {
        return true;
    }
    let claim = DiversityClaim {
        id: pending.entry.id.clone(),
        device_id: pending.entry.device_id.clone(),
        freq_bucket: (pending.entry.freq_hz + 2_500) / 5_000,
        started_at: pending.entry.started_at,
        ended_at: pending.ended_at,
        avg_snr_db: pending.avg_snr_db,
        claimed_at: Instant::now(),
    };
    {
        let mut claims = state.diversity_claims.lock();
        claims.retain(|c| c.claimed_at.elapsed() < Duration::from_secs(90));
        claims.push(claim.clone());
    }
    // Wait briefly for any sibling SDR's squelch hang-time to finish on the same transmission
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let claims = state.diversity_claims.lock();
    diversity_is_winner(&claims, &claim)
}

/// Real-time Voting Receiver selector with squelch-first instant switching and
/// `+3.0 dB` / `200 ms` anti-ping-pong hysteresis when multiple SDRs are open simultaneously.
#[derive(Debug, Clone)]
struct VotingMemberStatus {
    device_id: String,
    ema_snr_db: f32,
    squelch_open: bool,
    fresh: bool,
}

#[derive(Debug, Default)]
struct VotingSelector {
    active_device: Option<String>,
    challenger_device: Option<String>,
    challenger_dwell_ms: u32,
}

impl VotingSelector {
    const HYSTERESIS_DB: f32 = 3.0;
    const DWELL_MS: u32 = 200;

    /// Advance one pacing tick (`tick_ms`, e.g. 20 ms).
    /// Returns `(selected_device, switched_from_device, any_squelch_open)`.
    fn step(
        &mut self,
        members: &[VotingMemberStatus],
        tick_ms: u32,
    ) -> (Option<String>, Option<String>, bool) {
        let open_members: Vec<&VotingMemberStatus> = members
            .iter()
            .filter(|m| m.fresh && m.squelch_open)
            .collect();
        let any_open = !open_members.is_empty();

        // Pick best currently open candidate by EMA SNR
        let best_open = open_members
            .iter()
            .copied()
            .max_by(|a, b| a.ema_snr_db.total_cmp(&b.ema_snr_db));

        let prev_active = self.active_device.clone();

        if !any_open {
            // Nobody has squelch open; keep active_device sticky (or pick freshest) with zero chatter
            self.challenger_device = None;
            self.challenger_dwell_ms = 0;
            if self.active_device.is_none() {
                self.active_device = members
                    .iter()
                    .find(|m| m.fresh)
                    .or_else(|| members.first())
                    .map(|m| m.device_id.clone());
            }
            return (self.active_device.clone(), None, false);
        }

        let best = best_open.unwrap();
        let cur_status = self
            .active_device
            .as_ref()
            .and_then(|id| members.iter().find(|m| &m.device_id == id));

        let switch_now = match cur_status {
            // Rule 1: Current SDR is closed/offline while another SDR is open -> switch immediately (0ms!)
            None => true,
            Some(cur) if !cur.fresh || !cur.squelch_open => true,
            // Rule 2: Both active and best are open -> require >= +3 dB sustained for >= 200 ms
            Some(cur) if cur.device_id == best.device_id => {
                self.challenger_device = None;
                self.challenger_dwell_ms = 0;
                false
            }
            Some(cur) => {
                if best.ema_snr_db >= cur.ema_snr_db + Self::HYSTERESIS_DB {
                    if self.challenger_device.as_deref() == Some(best.device_id.as_str()) {
                        self.challenger_dwell_ms = self.challenger_dwell_ms.saturating_add(tick_ms);
                    } else {
                        self.challenger_device = Some(best.device_id.clone());
                        self.challenger_dwell_ms = tick_ms;
                    }
                    self.challenger_dwell_ms >= Self::DWELL_MS
                } else {
                    self.challenger_device = None;
                    self.challenger_dwell_ms = 0;
                    false
                }
            }
        };

        if switch_now {
            self.active_device = Some(best.device_id.clone());
            self.challenger_device = None;
            self.challenger_dwell_ms = 0;
            let switched_from = prev_active.filter(|p| p != &best.device_id);
            (self.active_device.clone(), switched_from, true)
        } else {
            (self.active_device.clone(), None, true)
        }
    }
}

/// Apply an in-place linear crossfade from `old_chunk` into `new_chunk` over `fade_samples`
/// so real-time SDR handoffs are completely free of clicks/pops.
fn apply_linear_crossfade(old_chunk: &[f32], new_chunk: &mut [f32], fade_samples: usize) {
    let n = fade_samples.min(old_chunk.len()).min(new_chunk.len());
    if n == 0 {
        return;
    }
    let denom = n as f32;
    for i in 0..n {
        let t = i as f32 / denom;
        new_chunk[i] = old_chunk[i] * (1.0 - t) + new_chunk[i] * t;
    }
}

/// Build real-time `DiversityVotingHub`s ONLY for primary SDRs that have at least one running
/// user-configured Diversity Companion (`companion.diversity_parent_id == Some(primary.id)`).
/// Returns per-companion shadow `PinnedChannelConfig` entries to schedule on each companion's GPU DDC.
fn start_diversity_voting_hubs(
    state: &Arc<OpenAirwaveState>,
    config: &AppConfig,
    rt_handle: &tokio::runtime::Handle,
) -> HashMap<String, Vec<PinnedChannelConfig>> {
    let mut shadow_by_dev: HashMap<String, Vec<PinnedChannelConfig>> = HashMap::new();
    let running_cfgs: HashMap<String, DeviceConfig> = state
        .devices
        .read()
        .iter()
        .map(|(k, v)| (k.clone(), v.config.clone()))
        .collect();
    if running_cfgs.is_empty() {
        return shadow_by_dev;
    }

    // Map primary_device_id -> ordered list of running companion DeviceConfigs.
    // Look up `parent_id` in `config.devices` (not only `running_cfgs`) so that if a Primary SDR
    // is offline/unplugged at startup, running Companion SDR(s) still automatically take over
    // all in-band analog channels (live listen, squelch recording, STT, and LLM).
    let mut companions_by_primary: HashMap<String, Vec<DeviceConfig>> = HashMap::new();
    for dev in &config.devices {
        let Some(cur) = running_cfgs.get(&dev.id) else {
            continue;
        };
        let Some(parent_id) = cur.diversity_parent() else {
            continue;
        };
        // Parent must exist in config and must itself be a primary (no multi-hop chains/cycles)
        let Some(parent_cfg) = config.devices.iter().find(|d| d.id == parent_id) else {
            continue;
        };
        if parent_cfg.diversity_parent().is_some() {
            continue;
        }
        companions_by_primary
            .entry(parent_id.to_string())
            .or_default()
            .push(cur.clone());
    }

    if companions_by_primary.is_empty() {
        return shadow_by_dev;
    }

    let audio_rate = config.dsp.audio_sample_rate;
    let rec_dir = PathBuf::from(&config.server.recordings_dir);

    for ch in &config.channels {
        let Some(companions) = companions_by_primary.get(&ch.device_id) else {
            continue;
        };
        let bw = ch.effective_bandwidth_hz();
        let covering: Vec<&DeviceConfig> = companions
            .iter()
            .filter(|comp| comp.covers_rf_freq_hz(ch.freq_hz, bw))
            .collect();
        if covering.is_empty() {
            continue;
        }

        if ch.mode.is_digital() {
            // Digital aviation channels (ACARS / VDL2) NEVER do mid-frame audio/IQ switching.
            // Each covering companion runs an independent acarsdec / dumpvdl2 decoder and feeds
            // `OpenAirwaveState::publish_aviation_msg` for 3-second packet-level deduplication.
            let mut mirrored = Vec::new();
            for comp in &covering {
                if config.channels.iter().any(|mc| {
                    mc.device_id == comp.id
                        && mc.mode == ch.mode
                        && (mc.freq_hz - ch.freq_hz).abs() <= 15_000
                }) {
                    continue;
                }
                mirrored.push(comp.id.as_str());
                let shadow_id = format!("__divshadow:{}:{}", comp.id, ch.id);
                shadow_by_dev
                    .entry(comp.id.clone())
                    .or_default()
                    .push(PinnedChannelConfig {
                        id: shadow_id,
                        name: ch.name.clone(),
                        device_id: comp.id.clone(),
                        freq_hz: ch.freq_hz,
                        mode: ch.mode,
                        bandwidth_hz: ch.bandwidth_hz,
                        squelch_db: ch.squelch_db,
                        record: false,
                        stt_enabled: false,
                        stt_prompt: None,
                        rtmp_url: None,
                        tcp_bind: None,
                    });
            }
            if !mirrored.is_empty() {
                tracing::info!(
                    freq_mhz = format!("{:.3}", ch.freq_hz as f64 / 1e6),
                    mode = ?ch.mode,
                    primary = %ch.id,
                    companions = ?mirrored,
                    "Started independent multi-SDR digital diversity decoding (3s packet-level dedup)"
                );
            }
            continue;
        }

        let primary = ch.clone();
        let any_record = primary.record || primary.stt_enabled;
        let any_stt = primary.stt_enabled;
        let custom_prompt = primary.stt_prompt.clone();

        let primary_running = running_cfgs.contains_key(&primary.device_id);
        let mut member_devs: Vec<(String, f32)> = Vec::with_capacity(1 + covering.len());
        let mut hub_channel_ids: Vec<String> = Vec::with_capacity(1 + covering.len());
        if let Some(p_cfg) = running_cfgs.get(&primary.device_id) {
            member_devs.push((primary.device_id.clone(), p_cfg.diversity_delay_ms));
            hub_channel_ids.push(primary.id.clone());
        }

        for comp in &covering {
            if config.channels.iter().any(|mc| {
                mc.device_id == comp.id
                    && !mc.mode.is_digital()
                    && (mc.freq_hz - primary.freq_hz).abs() <= 15_000
            }) {
                tracing::warn!(
                    companion = %comp.id,
                    primary = %primary.device_id,
                    freq_mhz = %format!("{:.3}", primary.freq_hz as f64 / 1e6),
                    "Diversity companion still has a manual analog channel overlapping a shadowed primary frequency; remove the duplicate companion channel to avoid redundant DDC work"
                );
            }
            member_devs.push((comp.id.clone(), comp.diversity_delay_ms));
            let shadow_id = format!("__divshadow:{}:{}", comp.id, primary.id);
            hub_channel_ids.push(shadow_id.clone());
            shadow_by_dev
                .entry(comp.id.clone())
                .or_default()
                .push(PinnedChannelConfig {
                    id: shadow_id,
                    name: primary.name.clone(),
                    device_id: comp.id.clone(),
                    freq_hz: primary.freq_hz,
                    mode: primary.mode,
                    bandwidth_hz: primary.bandwidth_hz,
                    squelch_db: primary.squelch_db,
                    record: false,
                    stt_enabled: false,
                    stt_prompt: None,
                    rtmp_url: None,
                    tcp_bind: None,
                });
        }

        let (frame_tx, frame_rx) = tokio::sync::mpsc::channel::<DiversityAudioFrame>(1024);
        let (audio_tx, _) = broadcast::channel::<Vec<f32>>(512);
        let metric_key = format!("div:{}:{:?}", primary.freq_hz, primary.mode);
        let stop_flag = Arc::new(AtomicBool::new(false));
        state.diversity_stop_flags.lock().push(Arc::clone(&stop_flag));

        {
            let mut tx_map = state.diversity_tx.write();
            let mut aud_map = state.diversity_audio.write();
            for cid in &hub_channel_ids {
                tx_map.insert(cid.clone(), frame_tx.clone());
            }
            aud_map.insert(primary.id.clone(), (metric_key.clone(), audio_tx.clone()));
        }

        tracing::info!(
            freq_mhz = format!("{:.3}", primary.freq_hz as f64 / 1e6),
            primary = %primary.id,
            primary_running,
            devices = ?member_devs,
            "Started user-configured multi-SDR Voting Diversity Hub (live listen + unified recording)"
        );

        let st_hub = Arc::clone(state);
        let rec_dir_c = rec_dir.clone();
        rt_handle.spawn(async move {
            run_diversity_voting_hub(
                st_hub,
                primary,
                member_devs,
                any_record,
                any_stt,
                custom_prompt,
                audio_rate,
                rec_dir_c,
                metric_key,
                audio_tx,
                frame_rx,
                stop_flag,
            )
            .await;
        });
    }

    shadow_by_dev
}

#[allow(clippy::too_many_arguments)]
async fn run_diversity_voting_hub(
    state: Arc<OpenAirwaveState>,
    primary: PinnedChannelConfig,
    member_devs: Vec<(String, f32)>,
    enable_record: bool,
    enable_stt: bool,
    custom_prompt: Option<String>,
    audio_rate: u32,
    rec_dir: PathBuf,
    metric_key: String,
    audio_tx: broadcast::Sender<Vec<f32>>,
    mut frame_rx: tokio::sync::mpsc::Receiver<DiversityAudioFrame>,
    stop_flag: Arc<AtomicBool>,
) {
    struct MemberState {
        device_id: String,
        audio_fifo: VecDeque<f32>,
        raw_fifo: VecDeque<f32>,
        /// Delayed `(signal_db, snr_db, ema_snr_db, squelch_open)` aligned with `delay_samples`.
        meta_fifo: VecDeque<(f32, f32, f32, bool)>,
        delay_samples: usize,
        delay_ticks: usize,
        max_fifo: usize,
        trim_target: usize,
        signal_db: f32,
        snr_db: f32,
        ema_snr_db: f32,
        ema_init: bool,
        tick_snr_sum: f64,
        tick_snr_cnt: u32,
        squelch_open: bool,
        last_rx: Option<Instant>,
    }

    let chunk_len = ((audio_rate as usize) / 50).max(1); // 20 ms = 480 samples @ 24 kHz
    let fade_len = ((audio_rate as usize) / 125).max(1); // 8 ms = 192 samples @ 24 kHz
    let max_offset_ms = member_devs
        .iter()
        .map(|(_, ms)| if ms.is_finite() { ms.clamp(-500.0, 500.0) } else { 0.0 })
        .fold(f32::NEG_INFINITY, f32::max);
    let max_offset_ms = if max_offset_ms.is_finite() { max_offset_ms } else { 0.0 };

    let mut members: Vec<MemberState> = member_devs
        .into_iter()
        .map(|(device_id, offset_ms)| {
            let clamped = if offset_ms.is_finite() {
                offset_ms.clamp(-500.0, 500.0)
            } else {
                0.0
            };
            let extra_delay_ms = (max_offset_ms - clamped).clamp(0.0, 500.0);
            let delay_samples = ((extra_delay_ms * audio_rate as f32) / 1000.0).round() as usize;
            let delay_ticks = (delay_samples + chunk_len / 2) / chunk_len;
            let trim_target = chunk_len * 3 + delay_samples;
            let max_fifo = chunk_len * 12 + delay_samples;
            let mut audio_fifo = VecDeque::with_capacity(max_fifo + chunk_len);
            let mut raw_fifo = VecDeque::with_capacity(max_fifo + chunk_len);
            let mut meta_fifo = VecDeque::with_capacity(delay_ticks + 2);
            if delay_samples > 0 {
                audio_fifo.resize(delay_samples, 0.0);
                raw_fifo.resize(delay_samples, 0.0);
            }
            for _ in 0..delay_ticks {
                meta_fifo.push_back((-120.0, 0.0, 0.0, false));
            }
            MemberState {
                device_id,
                audio_fifo,
                raw_fifo,
                meta_fifo,
                delay_samples,
                delay_ticks,
                max_fifo,
                trim_target,
                signal_db: -120.0,
                snr_db: 0.0,
                ema_snr_db: 0.0,
                ema_init: false,
                tick_snr_sum: 0.0,
                tick_snr_cnt: 0,
                squelch_open: false,
                last_rx: None,
            }
        })
        .collect();

    let mut selector = VotingSelector::default();
    let mut primed = false;
    let mut recorder = if enable_record {
        Some(SquelchRecorder::new(
            primary.id.clone(),
            primary.name.clone(),
            primary.device_id.clone(),
            primary.freq_hz,
            primary.mode,
            audio_rate,
            &rec_dir,
        ))
    } else {
        None
    };
    let mut open_frames_by_dev: HashMap<String, u32> = HashMap::new();
    let mut stall_tick = tokio::time::interval(Duration::from_millis(20));
    stall_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !stop_flag.load(Ordering::Relaxed) {
        let ingest_frame = |frame: DiversityAudioFrame, now: Instant, members: &mut [MemberState]| {
            if let Some(m) = members.iter_mut().find(|m| m.device_id == frame.device_id) {
                m.audio_fifo.extend(frame.audio_f32.iter().copied());
                m.raw_fifo.extend(frame.raw_audio_f32.iter().copied());
                if m.audio_fifo.len() > m.max_fifo {
                    let drop_n = m.audio_fifo.len().saturating_sub(m.trim_target);
                    m.audio_fifo.drain(..drop_n);
                }
                if m.raw_fifo.len() > m.max_fifo {
                    let drop_n = m.raw_fifo.len().saturating_sub(m.trim_target);
                    m.raw_fifo.drain(..drop_n);
                }
                m.signal_db = frame.signal_db;
                m.snr_db = frame.snr_db;
                if frame.snr_db.is_finite() {
                    m.tick_snr_sum += frame.snr_db as f64;
                    m.tick_snr_cnt = m.tick_snr_cnt.saturating_add(1);
                }
                m.squelch_open = frame.squelch_open;
                m.last_rx = Some(now);
            }
        };

        // Wake immediately on incoming SDR samples (zero wall-clock underrun jitter) or 20 ms stall check
        tokio::select! {
            maybe_frame = frame_rx.recv() => {
                let Some(first) = maybe_frame else { break; };
                let now = Instant::now();
                ingest_frame(first, now, &mut members);
                while let Ok(frame) = frame_rx.try_recv() {
                    ingest_frame(frame, now, &mut members);
                }
            }
            _ = stall_tick.tick() => {
                let now = Instant::now();
                while let Ok(frame) = frame_rx.try_recv() {
                    ingest_frame(frame, now, &mut members);
                }
            }
        }

        // Emit one or more full 20 ms chunks paced strictly by the active SDR's real sample availability
        // (zero blind 0.0 padding on burst jitter; re-primes to 40 ms after startup or stall).
        loop {
            let now = Instant::now();
            // Determine whether any fresh member has enough samples to run a 20 ms voting step
            let target_dev_id = selector
                .active_device
                .clone()
                .or_else(|| members.iter().find(|m| m.last_rx.is_some()).map(|m| m.device_id.clone()));
            let Some(check_dev) = target_dev_id else {
                break;
            };
            let check_ready = members
                .iter()
                .find(|m| m.device_id == check_dev)
                .map(|m| {
                    let avail = m.audio_fifo.len().min(m.raw_fifo.len());
                    let stale = m
                        .last_rx
                        .map(|t| now.duration_since(t) > Duration::from_millis(350))
                        .unwrap_or(true);
                    if stale {
                        // Active SDR stalled: allow step if another fresh member has >= delay_samples + chunk_len
                        members.iter().any(|o| {
                            o.device_id != check_dev
                                && o.last_rx
                                    .map(|t| now.duration_since(t) <= Duration::from_millis(350))
                                    .unwrap_or(false)
                                && o.audio_fifo.len().min(o.raw_fifo.len())
                                    >= o.delay_samples + chunk_len
                        })
                    } else if !primed {
                        avail >= m.trim_target
                    } else {
                        avail >= m.delay_samples + chunk_len
                    }
                })
                .unwrap_or(false);
            if !check_ready {
                break;
            }
            primed = true;

            // Update sample-rate-independent EMA SNR exactly once per 20 ms emission tick,
            // and align metadata with each member's configured latency compensation delay.
            let mut eff_meta: HashMap<String, (f32, f32, f32, bool)> =
                HashMap::with_capacity(members.len());
            for m in &mut members {
                if m.tick_snr_cnt > 0 {
                    let tick_avg = (m.tick_snr_sum / m.tick_snr_cnt as f64) as f32;
                    if !m.ema_init {
                        m.ema_snr_db = tick_avg;
                        m.ema_init = true;
                    } else {
                        m.ema_snr_db = 0.65 * m.ema_snr_db + 0.35 * tick_avg;
                    }
                    m.tick_snr_sum = 0.0;
                    m.tick_snr_cnt = 0;
                }
                let cur_tuple = (m.signal_db, m.snr_db, m.ema_snr_db, m.squelch_open);
                let aligned = if m.delay_ticks > 0 {
                    m.meta_fifo.push_back(cur_tuple);
                    while m.meta_fifo.len() > m.delay_ticks + 1 {
                        m.meta_fifo.pop_front();
                    }
                    m.meta_fifo.pop_front().unwrap_or(cur_tuple)
                } else {
                    cur_tuple
                };
                eff_meta.insert(m.device_id.clone(), aligned);
            }

            let statuses: Vec<VotingMemberStatus> = members
                .iter()
                .map(|m| {
                    let (_, _, ema_snr_db, squelch_open) = eff_meta
                        .get(&m.device_id)
                        .copied()
                        .unwrap_or((m.signal_db, m.snr_db, m.ema_snr_db, m.squelch_open));
                    VotingMemberStatus {
                        device_id: m.device_id.clone(),
                        ema_snr_db,
                        squelch_open,
                        fresh: m
                            .last_rx
                            .map(|t| now.duration_since(t) <= Duration::from_millis(350))
                            .unwrap_or(false),
                    }
                })
                .collect();

            if !statuses.iter().any(|s| s.fresh) {
                primed = false;
                break;
            }

            let (selected_opt, switched_from, any_open) = selector.step(&statuses, 20);
            let Some(selected_dev) = selected_opt else {
                break;
            };

            // Verify selected SDR actually has its delay cushion + a full 20 ms chunk before popping
            let sel_ready = members
                .iter()
                .find(|m| m.device_id == selected_dev)
                .map(|m| m.audio_fifo.len().min(m.raw_fifo.len()) >= m.delay_samples + chunk_len)
                .unwrap_or(false);
            if !sel_ready {
                break;
            }

            // Pop full 20 ms from selected SDR, and pop non-selected SDRs only when they have >= delay_samples + chunk_len
            // so late bursts never get zero-padded and each SDR keeps its exact delay alignment cushion.
            let mut popped_audio: HashMap<String, Vec<f32>> = HashMap::with_capacity(members.len());
            let mut popped_raw: HashMap<String, Vec<f32>> = HashMap::with_capacity(members.len());
            let mut sel_sig = -120.0f32;
            let mut sel_snr = 0.0f32;
            for m in &mut members {
                if m.device_id == selected_dev {
                    let (sig, snr, _, _) = eff_meta
                        .get(&m.device_id)
                        .copied()
                        .unwrap_or((m.signal_db, m.snr_db, m.ema_snr_db, m.squelch_open));
                    sel_sig = sig;
                    sel_snr = snr;
                }
                let min_need = m.delay_samples + chunk_len;
                if m.audio_fifo.len() >= min_need && m.raw_fifo.len() >= min_need {
                    let a: Vec<f32> = m.audio_fifo.drain(..chunk_len).collect();
                    let r: Vec<f32> = m.raw_fifo.drain(..chunk_len).collect();
                    popped_audio.insert(m.device_id.clone(), a);
                    popped_raw.insert(m.device_id.clone(), r);
                }
            }

            let Some(mut out_audio) = popped_audio.remove(&selected_dev) else {
                break;
            };
            let Some(mut out_raw) = popped_raw.remove(&selected_dev) else {
                break;
            };

            if let Some(ref prev_dev) = switched_from {
                if let Some(old_a) = popped_audio.get(prev_dev) {
                    apply_linear_crossfade(old_a, &mut out_audio, fade_len);
                }
                if let Some(old_r) = popped_raw.get(prev_dev) {
                    apply_linear_crossfade(old_r, &mut out_raw, fade_len);
                }
                tracing::debug!(
                    freq_mhz = format!("{:.3}", primary.freq_hz as f64 / 1e6),
                    from = %prev_dev,
                    to = %selected_dev,
                    snr_db = format!("{:.1}", sel_snr),
                    "Voting Diversity Hub switched active SDR with 8ms crossfade"
                );
            }

            // 1. Live Listen fan-out + voted S-meter
            if audio_tx.receiver_count() > 0 {
                let _ = audio_tx.send(out_audio);
            }
            state
                .channel_metrics
                .write()
                .insert(metric_key.clone(), (sel_sig, sel_snr, any_open));

            // 2. Unified Voting Recording + STT/LLM pipeline
            if any_open {
                *open_frames_by_dev.entry(selected_dev.clone()).or_insert(0) += 1;
            }
            if let Some(ref mut rec) = recorder {
                if let Some(mut pending) = rec.feed_with_snr(&out_raw, any_open, sel_snr) {
                    // Attribute recording to whichever SDR carried the majority of open-squelch frames
                    let total_open: u32 = open_frames_by_dev.values().sum();
                    if let Some((maj_dev, _)) = open_frames_by_dev.iter().max_by_key(|(_, &c)| c) {
                        pending.entry.device_id = maj_dev.clone();
                    }
                    if total_open > 0 && open_frames_by_dev.len() >= 2 {
                        let multi_contrib = open_frames_by_dev
                            .values()
                            .filter(|&&c| (c as f32 / total_open as f32) >= 0.15)
                            .count();
                        if multi_contrib >= 2 {
                            tracing::info!(
                                freq_mhz = format!("{:.3}", primary.freq_hz as f64 / 1e6),
                                channel = %primary.id,
                                devices = ?open_frames_by_dev,
                                duration_secs = format!("{:.1}", pending.entry.duration_secs),
                                "Voting Diversity Recorder seamlessly stitched multi-SDR transmission"
                            );
                        }
                    }
                    open_frames_by_dev.clear();

                    let state_bg = Arc::clone(&state);
                    let run_stt = enable_stt && state.stt_client.is_enabled();
                    let ch_id = primary.id.clone();
                    let ch_name = primary.name.clone();
                    let freq_hz = primary.freq_hz;
                    let custom_base = custom_prompt.clone();
                    let ended_at = pending.ended_at;
                    let live_codec: Option<String> = {
                        let srv = &state.config.read().server;
                        if srv.auto_compress_enabled && srv.auto_compress_min_age_hours == 0 {
                            Some(srv.auto_compress_codec.clone())
                        } else {
                            None
                        }
                    };

                    tokio::spawn(async move {
                        if pending.is_likely_static() {
                            tracing::debug!(channel = %ch_id, "Dropped continuous static/carrier diversity clip");
                            return;
                        }
                        let res = tokio::task::spawn_blocking(move || {
                            pending
                                .persist_with_codec(live_codec.as_deref())
                                .map(Some)
                        })
                        .await;
                        let (entry, wav, disk_len) = match res {
                            Ok(Ok(Some(triple))) => triple,
                            Ok(Ok(None)) => return,
                            Ok(Err(e)) => {
                                tracing::error!(channel = %ch_id, "Diversity recording persist error: {e:#}");
                                return;
                            }
                            Err(e) => {
                                tracing::error!(channel = %ch_id, "Diversity recording task join error: {e:#}");
                                return;
                            }
                        };
                        if let Err(e) = state_bg.db.insert_recording(&entry, disk_len) {
                            tracing::warn!(channel = %ch_id, "SQLite insert_recording failed: {e:#}");
                        }
                        let (used_after, rec_dir_s, max_bytes) = {
                            let mut used = state_bg.disk_used_bytes.write();
                            *used = used.saturating_add(disk_len);
                            *state_bg.disk_file_count.write() += 1;
                            let s = &state_bg.config.read().server;
                            (
                                *used,
                                state_bg.active_recordings_dir.to_string_lossy().to_string(),
                                s.max_recordings_mb.saturating_mul(1024 * 1024),
                            )
                        };
                        if max_bytes > 0 && used_after > max_bytes {
                            let db_p = Arc::clone(&state_bg.db);
                            let st_p = Arc::clone(&state_bg);
                            tokio::task::spawn_blocking(move || {
                                if let Err(e) = db_p.prune_oldest_indexed(
                                    std::path::Path::new(&rec_dir_s),
                                    &st_p.disk_used_bytes,
                                    &st_p.disk_file_count,
                                    max_bytes,
                                ) {
                                    tracing::warn!("Indexed FIFO disk prune error: {e:#}");
                                }
                            });
                        }
                        {
                            let mut q = state_bg.recordings.write();
                            if q.len() >= 500 {
                                q.pop_back();
                            }
                            q.push_front(entry.clone());
                        }
                        let _ = state_bg.recording_tx.send(entry.clone());

                        if run_stt {
                            let stt = Arc::clone(&state_bg.stt_client);
                            let dynamic_prompt = build_contextual_atc_prompt(
                                &state_bg,
                                &ch_id,
                                &ch_name,
                                custom_base.as_deref(),
                            );
                            let rec_id = entry.id.clone();
                            let audio_url = format!("/api/recordings/{}", entry.file_name);
                            match stt
                                .transcribe_wav(
                                    wav,
                                    &ch_id,
                                    &ch_name,
                                    freq_hz,
                                    entry.duration_secs,
                                    ended_at,
                                    Some(rec_id.clone()),
                                    Some(audio_url),
                                    Some(dynamic_prompt.as_str()),
                                )
                                .await
                            {
                                Ok(mut tr) if !is_junk_transcript(&tr.text) => {
                                    if state_bg.llm_client.is_enabled() {
                                        let recent_ctx = build_recent_freq_context(&state_bg, &ch_id);
                                        match state_bg
                                            .llm_client
                                            .enrich_atc(&ch_name, &tr.text, &recent_ctx)
                                            .await
                                        {
                                            Ok(enr) => {
                                                if let Some(ref trace) = enr.trace {
                                                    let _ = state_bg.db.insert_llm_log(
                                                        tr.recording_id.as_deref(),
                                                        Some(&tr.id),
                                                        &ch_id,
                                                        &ch_name,
                                                        trace,
                                                    );
                                                }
                                                tr.flight = enr.flight;
                                                tr.text = enr.text;
                                            }
                                            Err(e) => {
                                                tracing::warn!(channel = %ch_id, "LLM enrich failed: {e:#}");
                                            }
                                        }
                                    }
                                    if is_junk_transcript(&tr.text) {
                                        return;
                                    }
                                    if tr.flight.is_none() {
                                        tr.flight = extract_offline_callsigns(&tr.text);
                                    }
                                    if let Some(r) = state_bg
                                        .recordings
                                        .write()
                                        .iter_mut()
                                        .find(|r| r.id == rec_id)
                                    {
                                        r.transcript = Some(tr.text.clone());
                                    }
                                    if let Ok(valid_url) = state_bg
                                        .db
                                        .insert_transcript(&tr, &state_bg.active_recordings_dir)
                                    {
                                        tr.audio_url = valid_url;
                                    }
                                    let mut tq = state_bg.transcripts.write();
                                    if tq.len() >= 500 {
                                        tq.pop_back();
                                    }
                                    tq.push_front(tr.clone());
                                    let _ = state_bg.transcript_tx.send(tr);
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    tracing::warn!(channel = %ch_id, "ATC STT request failed: {e:#}");
                                }
                            }
                        }
                    });
                }
            }
            // Clear frame attribution histogram whenever squelch closes (prevents <0.6s dropped breaks from leaking)
            if !any_open && !open_frames_by_dev.is_empty() {
                open_frames_by_dev.clear();
            }
        }
    }
}

fn aviation_dedup_key(msg: &AviationMessage) -> String {
    let freq_bucket = (msg.freq_hz + 2_500) / 5_000;
    let tail = msg.tail.as_deref().unwrap_or("").trim();
    let label = msg.label.as_deref().unwrap_or("").trim();
    let norm_text: String = msg
        .text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    format!("{}|{}|{}|{}|{}", msg.protocol, freq_bucket, tail, label, norm_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_offline_callsigns_no_false_rewriting() {
        // Preserves exact ICAO callsigns without forced fuzzy ADS-B rewriting
        assert_eq!(
            extract_offline_callsigns("UAL0179 RWY05 QNH1018 contact BAW0197"),
            Some("BAW0197,UAL0179".to_string())
        );
        // Rejects non-callsign aviation tokens
        assert_eq!(extract_offline_callsigns("RWY05 QNH1018 ALT3000"), None);
    }

    #[test]
    fn test_merge_adsb_feeds_combines_split_receivers() {
        let south = serde_json::json!({
            "now": 1000.0,
            "aircraft": [
                // South receiver heard callsign + squawk 10s ago, older position
                {"hex": "a1b2c3", "flight": "DEMO123 ", "squawk": "2704", "alt_baro": 18000, "lat": 37.60, "lon": -122.35, "seen": 10.0, "seen_pos": 12.0},
                // Stale target (>60s) must be dropped
                {"hex": "a00001", "flight": "OLD101", "lat": 37.50, "lon": -122.30, "seen": 65.0}
            ]
        });
        let north = serde_json::json!({
            "now": 1001.0,
            "aircraft": [
                // North receiver heard fresh position & float altitude 0.4s ago, but hasn't decoded callsign yet
                {"hex": "a1b2c3", "alt_baro": 18500.0, "gs": 395.0, "track": 18.0, "lat": 37.65, "lon": -122.40, "seen": 0.4, "seen_pos": 0.4},
                // Distant north target with GPS position only (no callsign frame yet)
                {"hex": "~8990aa", "alt_baro": 36000, "lat": 38.90, "lon": -122.10, "seen": 1.2, "seen_pos": 1.2}
            ]
        });
        let merged = merge_adsb_feeds(&[(0, south, 1.0), (1, north, 0.0)]);
        assert!(!merged.contains_key("OLD101"));
        let demo = merged.get("DEMO123").expect("merged DEMO123");
        assert_eq!(demo.hex, "A1B2C3");
        assert_eq!(demo.squawk.as_deref(), Some("2704"));
        assert_eq!(demo.alt_baro, Some(18500));
        assert_eq!(demo.lat, Some(37.65));
        assert_eq!(demo.lon, Some(-122.40));
        let hex_only = merged.get("#~8990AA").expect("positioned pseudo-ICAO target preserves ~");
        assert_eq!(hex_only.lat, Some(38.90));
    }

    #[test]
    fn test_diversity_selection_picks_higher_snr_receiver() {
        let t0 = chrono::Utc::now();
        let t1 = t0 + chrono::Duration::seconds(4);
        let south_weak = DiversityClaim {
            id: "a-south".into(),
            device_id: "sdr-south".into(),
            freq_bucket: (121_350_000 + 2_500) / 5_000,
            started_at: t0,
            ended_at: t1,
            avg_snr_db: 9.5,
            claimed_at: Instant::now(),
        };
        let north_strong = DiversityClaim {
            id: "b-north".into(),
            device_id: "sdr-north".into(),
            freq_bucket: (121_350_000 + 2_500) / 5_000,
            started_at: t0 + chrono::Duration::milliseconds(300),
            ended_at: t1 + chrono::Duration::milliseconds(400),
            avg_snr_db: 26.2,
            claimed_at: Instant::now(),
        };
        let claims = vec![south_weak.clone(), north_strong.clone()];
        assert!(!diversity_is_winner(&claims, &south_weak));
        assert!(diversity_is_winner(&claims, &north_strong));

        // Non-overlapping back-and-forth Tower (0..1s, 30 dB) + Pilot reply (1.5..3.5s, 15 dB) MUST both survive
        let tower = DiversityClaim {
            id: "c-tower".into(),
            device_id: "sdr-south".into(),
            freq_bucket: (118_100_000 + 2_500) / 5_000,
            started_at: t0,
            ended_at: t0 + chrono::Duration::seconds(1),
            avg_snr_db: 30.0,
            claimed_at: Instant::now(),
        };
        let pilot = DiversityClaim {
            id: "d-pilot".into(),
            device_id: "sdr-north".into(),
            freq_bucket: (118_100_000 + 2_500) / 5_000,
            started_at: t0 + chrono::Duration::milliseconds(1500),
            ended_at: t0 + chrono::Duration::milliseconds(3500),
            avg_snr_db: 15.0,
            claimed_at: Instant::now(),
        };
        let back_and_forth = vec![tower.clone(), pilot.clone()];
        assert!(diversity_is_winner(&back_and_forth, &tower));
        assert!(diversity_is_winner(&back_and_forth, &pilot));
    }

    #[test]
    fn test_voting_selector_squelch_first_and_hysteresis_dwell() {
        let mut sel = VotingSelector::default();
        // 1. South Tower opens squelch while North is closed -> immediate select South
        let (active, sw, open) = sel.step(
            &[
                VotingMemberStatus { device_id: "b210".into(), ema_snr_db: 28.0, squelch_open: true, fresh: true },
                VotingMemberStatus { device_id: "pluto".into(), ema_snr_db: 4.0, squelch_open: false, fresh: true },
            ],
            20,
        );
        assert_eq!(active.as_deref(), Some("b210"));
        assert!(sw.is_none());
        assert!(open);

        // 2. Both open, North is only +2.0 dB stronger (< 3 dB hysteresis) -> must NOT ping-pong
        for _ in 0..20 {
            let (a, sw, _) = sel.step(
                &[
                    VotingMemberStatus { device_id: "b210".into(), ema_snr_db: 18.0, squelch_open: true, fresh: true },
                    VotingMemberStatus { device_id: "pluto".into(), ema_snr_db: 20.0, squelch_open: true, fresh: true },
                ],
                20,
            );
            assert_eq!(a.as_deref(), Some("b210"));
            assert!(sw.is_none());
        }

        // 3. Both open, North is +5.0 dB stronger -> holds until 200 ms (10 ticks), then switches cleanly
        for tick in 1..=9 {
            let (a, sw, _) = sel.step(
                &[
                    VotingMemberStatus { device_id: "b210".into(), ema_snr_db: 15.0, squelch_open: true, fresh: true },
                    VotingMemberStatus { device_id: "pluto".into(), ema_snr_db: 20.0, squelch_open: true, fresh: true },
                ],
                20,
            );
            assert_eq!(a.as_deref(), Some("b210"), "switched too early at tick {tick}");
            assert!(sw.is_none());
        }
        let (a, sw, _) = sel.step(
            &[
                VotingMemberStatus { device_id: "b210".into(), ema_snr_db: 15.0, squelch_open: true, fresh: true },
                VotingMemberStatus { device_id: "pluto".into(), ema_snr_db: 20.0, squelch_open: true, fresh: true },
            ],
            20,
        );
        assert_eq!(a.as_deref(), Some("pluto"));
        assert_eq!(sw.as_deref(), Some("b210"));

        // 4. North closes squelch while South immediately opens -> 0 ms instant switch back to South
        let (a, sw, _) = sel.step(
            &[
                VotingMemberStatus { device_id: "b210".into(), ema_snr_db: 30.0, squelch_open: true, fresh: true },
                VotingMemberStatus { device_id: "pluto".into(), ema_snr_db: 3.0, squelch_open: false, fresh: true },
            ],
            20,
        );
        assert_eq!(a.as_deref(), Some("b210"));
        assert_eq!(sw.as_deref(), Some("pluto"));

        // 5. Crossfade math sanity check
        let old = vec![1.0f32; 8];
        let mut new = vec![0.0f32; 8];
        apply_linear_crossfade(&old, &mut new, 4);
        assert!((new[0] - 1.0).abs() < 1e-6);
        assert!((new[2] - 0.5).abs() < 1e-6);
        assert!((new[4] - 0.0).abs() < 1e-6);
    }

    #[test]
    fn test_aviation_dedup_key_normalizes_whitespace_and_freq() {
        let base = AviationMessage {
            id: "1".into(),
            protocol: "ACARS".into(),
            channel_id: "acars-1".into(),
            freq_hz: 131_225_000,
            timestamp: chrono::Utc::now(),
            flight: Some("UAL0179".into()),
            tail: Some("N0179X".into()),
            label: Some("A3".into()),
            text: "CLRD TO YYYY\r\nOFF 05   VIA SID1A".into(),
            signal_db: Some(-12.0),
        };
        let mut from_companion = base.clone();
        from_companion.id = "2".into();
        from_companion.channel_id = "__divshadow:comp:acars-1".into();
        from_companion.freq_hz = 131_226_200; // slight PPM offset within same 5 kHz bucket
        from_companion.text = "CLRD TO YYYY\nOFF 05 VIA SID1A  ".into();
        from_companion.signal_db = Some(-18.5);
        assert_eq!(aviation_dedup_key(&base), aviation_dedup_key(&from_companion));

        let mut different = base.clone();
        different.text = "CLRD TO KSFO OFF 05".into();
        assert_ne!(aviation_dedup_key(&base), aviation_dedup_key(&different));
    }
}
