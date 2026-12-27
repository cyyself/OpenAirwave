//! OAW-Link v1: Lightweight distributed edge-to-hub protocol for OpenAirwave.
//!
//! Instead of streaming 400–600 Mbps of raw wideband IQ over TCP, edge nodes run local DSP
//! (FPGA PL, GPU, or CPU) and push only:
//! - `0x01` Binary: 20 fps 1024-bin `u8` waterfall (~160 kbps)
//! - `0x02` Binary: squelch-gated 20 ms mono `PCM16_LE` audio + RF `signal_db` / `snr_db` / `squelch_open`
//! - JSON Text: `hello`, `sync_channels`, and decoded `aviation` (ACARS / VDL2) messages.

use crate::engine::{DiversityAudioFrame, OpenAirwaveState, WaterfallPacket};
use anyhow::{anyhow, Context, Result};
use axum::extract::ws::{Message as AxumMsg, WebSocket};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use openairwave_core::{AppConfig, AviationMessage, DemodMode, PinnedChannelConfig};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use uuid::Uuid;

pub const PKT_WATERFALL: u8 = 0x01;
pub const PKT_AUDIO: u8 = 0x02;
pub const CODEC_PCM16_LE: u8 = 0;
pub const FLAG_SQUELCH_OPEN: u8 = 0x01;
pub const FLAG_HAS_RF_SNR: u8 = 0x02;
pub const FLAG_HAS_AUDIO: u8 = 0x04;
pub const AUDIO_HDR_LEN: usize = 21;
pub const MAX_WATERFALL_BINS: usize = 16_384;
pub const MAX_AUDIO_SAMPLES_PER_FRAME: usize = 24_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EdgeTextMsg {
    Hello {
        #[serde(default)]
        protocol: String,
        device_id: String,
        #[serde(default)]
        backend: String,
        center_freq_hz: i64,
        sample_rate_hz: u32,
        #[serde(default = "default_audio_sr")]
        audio_sample_rate: u32,
    },
    SyncChannels {
        device_id: String,
        channels: Vec<EdgeChannelSpec>,
    },
    Aviation {
        protocol: String,
        channel_id: String,
        freq_hz: i64,
        #[serde(default)]
        flight: Option<String>,
        #[serde(default)]
        tail: Option<String>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        text: String,
        #[serde(default)]
        signal_db: Option<f32>,
    },
}

fn default_audio_sr() -> u32 {
    24_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgeChannelSpec {
    pub slot: u16,
    pub channel_id: String,
    #[serde(default)]
    pub name: String,
    pub freq_hz: i64,
    pub mode: DemodMode,
    pub bandwidth_hz: u32,
    pub squelch_db: f32,
}

#[derive(Debug, Clone)]
pub struct DecodedAudioFrame {
    pub slot: u16,
    #[allow(dead_code)]
    pub codec: u8,
    pub flags: u8,
    pub signal_db: f32,
    pub snr_db: f32,
    #[allow(dead_code)]
    pub ts_ms: u64,
    pub samples_f32: Vec<f32>,
}

pub fn encode_waterfall_frame(center_freq_hz: i64, sample_rate_hz: u32, bins_u8: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(13 + bins_u8.len());
    buf.push(PKT_WATERFALL);
    buf.extend_from_slice(&center_freq_hz.to_le_bytes());
    buf.extend_from_slice(&sample_rate_hz.to_le_bytes());
    buf.extend_from_slice(bins_u8);
    buf
}

pub fn decode_waterfall_frame(data: &[u8]) -> Option<(i64, u32, Vec<u8>)> {
    if data.len() < 14 || data[0] != PKT_WATERFALL {
        return None;
    }
    let bin_len = data.len() - 13;
    if bin_len == 0 || bin_len > MAX_WATERFALL_BINS {
        return None;
    }
    let cf = i64::from_le_bytes(data[1..9].try_into().ok()?);
    let sr = u32::from_le_bytes(data[9..13].try_into().ok()?);
    if sr == 0 {
        return None;
    }
    Some((cf, sr, data[13..].to_vec()))
}

pub fn encode_audio_frame(
    slot: u16,
    squelch_open: bool,
    has_rf_snr: bool,
    signal_db: f32,
    snr_db: f32,
    ts_ms: u64,
    samples_f32: Option<&[f32]>,
) -> Vec<u8> {
    let payload_samples = samples_f32.unwrap_or(&[]);
    let mut flags = 0u8;
    if squelch_open {
        flags |= FLAG_SQUELCH_OPEN;
    }
    if has_rf_snr {
        flags |= FLAG_HAS_RF_SNR;
    }
    if !payload_samples.is_empty() {
        flags |= FLAG_HAS_AUDIO;
    }
    let mut buf = Vec::with_capacity(AUDIO_HDR_LEN + payload_samples.len() * 2);
    buf.push(PKT_AUDIO);
    buf.extend_from_slice(&slot.to_le_bytes());
    buf.push(CODEC_PCM16_LE);
    buf.push(flags);
    buf.extend_from_slice(&signal_db.to_le_bytes());
    buf.extend_from_slice(&snr_db.to_le_bytes());
    buf.extend_from_slice(&ts_ms.to_le_bytes());
    for &s in payload_samples {
        let v = (s * 32767.0).clamp(-32768.0, 32767.0) as i16;
        buf.extend_from_slice(&v.to_le_bytes());
    }
    buf
}

pub fn decode_audio_frame(data: &[u8]) -> Option<DecodedAudioFrame> {
    if data.len() < AUDIO_HDR_LEN || data[0] != PKT_AUDIO {
        return None;
    }
    let slot = u16::from_le_bytes(data[1..3].try_into().ok()?);
    let codec = data[3];
    if codec != CODEC_PCM16_LE {
        return None;
    }
    let flags = data[4];
    let signal_db = f32::from_le_bytes(data[5..9].try_into().ok()?);
    let snr_db = f32::from_le_bytes(data[9..13].try_into().ok()?);
    let ts_ms = u64::from_le_bytes(data[13..21].try_into().ok()?);
    let pcm_bytes = &data[AUDIO_HDR_LEN..];
    if pcm_bytes.len() % 2 != 0 {
        return None;
    }
    let n_samples = pcm_bytes.len() / 2;
    if n_samples > MAX_AUDIO_SAMPLES_PER_FRAME {
        return None;
    }
    let mut samples_f32 = Vec::with_capacity(n_samples);
    for chunk in pcm_bytes.chunks_exact(2) {
        let v = i16::from_le_bytes([chunk[0], chunk[1]]);
        samples_f32.push(v as f32 / 32768.0);
    }
    Some(DecodedAudioFrame {
        slot,
        codec,
        flags,
        signal_db,
        snr_db,
        ts_ms,
        samples_f32,
    })
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Hub-side WebSocket ingest handler (`/ws/edge`) for an OAW-Link v1 remote edge node.
pub async fn handle_edge_ws(mut socket: WebSocket, state: Arc<OpenAirwaveState>) {
    // 1. Wait for `hello` handshake (5s timeout)
    let hello = match tokio::time::timeout(Duration::from_secs(5), socket.next()).await {
        Ok(Some(Ok(AxumMsg::Text(txt)))) => match serde_json::from_str::<EdgeTextMsg>(&txt) {
            Ok(EdgeTextMsg::Hello {
                device_id,
                backend,
                center_freq_hz,
                sample_rate_hz,
                audio_sample_rate,
                ..
            }) => (
                device_id,
                backend,
                center_freq_hz,
                sample_rate_hz,
                audio_sample_rate,
            ),
            _ => {
                tracing::warn!("OAW-Link edge sent invalid hello frame");
                return;
            }
        },
        _ => return,
    };

    let (device_id, backend, center_freq_hz, sample_rate_hz, edge_audio_sr) = hello;
    let Some(dev_rt) = state.devices.read().get(&device_id).cloned() else {
        tracing::warn!(
            device_id = %device_id,
            "Rejected OAW-Link edge connection: unknown device_id (configure driver = \"oaw-link\" in openairwave.toml)"
        );
        return;
    };
    if dev_rt.sdr.lock().is_some() {
        tracing::warn!(
            device_id = %device_id,
            "Rejected OAW-Link edge connection: target device_id is a local physical SDR"
        );
        return;
    }

    // Bump connection generation so any stale half-open previous socket immediately exits
    // and cannot clobber `remote_online` when it later drops.
    let my_gen = dev_rt.remote_conn_gen.fetch_add(1, Ordering::AcqRel) + 1;

    // Mark remote device online and update runtime metadata
    *dev_rt.backend_name.write() = if backend.trim().is_empty() {
        "OAW-Link Remote".to_string()
    } else {
        format!("OAW-Link ({})", backend.trim())
    };
    dev_rt.remote_online.store(true, Ordering::Release);

    // 2. Build channel slot map (direct + __divshadow channels assigned to this edge device)
    let assigned_channels: Vec<PinnedChannelConfig> = state
        .edge_channels
        .read()
        .get(&device_id)
        .cloned()
        .unwrap_or_default();

    let mut slot_to_ch: Vec<String> = Vec::with_capacity(assigned_channels.len());
    let mut specs: Vec<EdgeChannelSpec> = Vec::with_capacity(assigned_channels.len());
    {
        let mut pinned = state.pinned_audio.write();
        for (idx, ch) in assigned_channels.iter().enumerate() {
            if idx >= u16::MAX as usize {
                break;
            }
            slot_to_ch.push(ch.id.clone());
            pinned
                .entry(ch.id.clone())
                .or_insert_with(|| broadcast::channel::<Vec<f32>>(512).0);
            specs.push(EdgeChannelSpec {
                slot: idx as u16,
                channel_id: ch.id.clone(),
                name: ch.name.clone(),
                freq_hz: ch.freq_hz,
                mode: ch.mode,
                bandwidth_hz: ch.effective_bandwidth_hz(),
                squelch_db: ch.squelch_db,
            });
        }
    }
    *dev_rt.active_channels.write() = specs.len();

    let sync_msg = EdgeTextMsg::SyncChannels {
        device_id: device_id.clone(),
        channels: specs.clone(),
    };
    if let Ok(txt) = serde_json::to_string(&sync_msg) {
        if socket.send(AxumMsg::Text(txt.into())).await.is_err() {
            if dev_rt.remote_conn_gen.load(Ordering::Acquire) == my_gen {
                dev_rt.remote_online.store(false, Ordering::Release);
            }
            return;
        }
    }

    let hub_audio_sr = state.config.read().dsp.audio_sample_rate;
    if edge_audio_sr != 0 && edge_audio_sr != hub_audio_sr {
        tracing::warn!(
            device_id = %device_id,
            edge_audio_sr,
            hub_audio_sr,
            "OAW-Link edge audio_sample_rate differs from Hub audio_sample_rate; align both for best Voting Diversity quality"
        );
    }

    tracing::info!(
        device_id = %device_id,
        backend = %backend,
        center_mhz = format!("{:.3}", center_freq_hz as f64 / 1e6),
        sr_msps = format!("{:.2}", sample_rate_hz as f64 / 1e6),
        edge_audio_sr,
        channels = specs.len(),
        gen = my_gen,
        "OAW-Link edge node connected"
    );

    let silence_chunk = vec![0.0f32; ((hub_audio_sr as usize) / 50).max(1)]; // 20 ms silence

    // 3. Ingest loop with 30s read idle timeout and superseded-generation check
    loop {
        if dev_rt.remote_conn_gen.load(Ordering::Acquire) != my_gen {
            tracing::info!(device_id = %device_id, gen = my_gen, "Superseded by newer OAW-Link edge connection; closing old socket");
            break;
        }
        let next_frame = match tokio::time::timeout(Duration::from_secs(30), socket.next()).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(_) => {
                tracing::warn!(device_id = %device_id, gen = my_gen, "OAW-Link edge idle timeout (30s); closing socket");
                break;
            }
        };
        if dev_rt.remote_conn_gen.load(Ordering::Acquire) != my_gen {
            break;
        }
        match next_frame {
            Ok(AxumMsg::Binary(bin)) => {
                if bin.is_empty() {
                    continue;
                }
                match bin[0] {
                    PKT_WATERFALL => {
                        if let Some((cf, sr, bins_u8)) = decode_waterfall_frame(&bin) {
                            let _ = state.wf_tx.send(WaterfallPacket {
                                device_id: device_id.clone(),
                                center_freq_hz: cf,
                                sample_rate_hz: sr,
                                bins_u8,
                            });
                        }
                    }
                    PKT_AUDIO => {
                        if let Some(pkt) = decode_audio_frame(&bin) {
                            let Some(ch_id) = slot_to_ch.get(pkt.slot as usize) else {
                                continue;
                            };
                            let squelch_open = (pkt.flags & FLAG_SQUELCH_OPEN) != 0;
                            let sig = if pkt.signal_db.is_finite() {
                                pkt.signal_db
                            } else {
                                -120.0
                            };
                            let snr = if pkt.snr_db.is_finite() {
                                pkt.snr_db
                            } else {
                                0.0
                            };
                            state
                                .channel_metrics
                                .write()
                                .insert(ch_id.clone(), (sig, snr, squelch_open));

                            let audio_vec = if !pkt.samples_f32.is_empty() {
                                pkt.samples_f32
                            } else {
                                silence_chunk.clone()
                            };

                            if let Some(tx) = state.pinned_audio.read().get(ch_id) {
                                if tx.receiver_count() > 0 {
                                    let _ = tx.send(audio_vec.clone());
                                }
                            }
                            if let Some(dtx) = state.diversity_tx.read().get(ch_id) {
                                let _ = dtx.try_send(DiversityAudioFrame {
                                    device_id: device_id.clone(),
                                    raw_audio_f32: audio_vec.clone(),
                                    audio_f32: audio_vec,
                                    signal_db: sig,
                                    snr_db: snr,
                                    squelch_open,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(AxumMsg::Text(txt)) => {
                if let Ok(EdgeTextMsg::Aviation {
                    protocol,
                    channel_id,
                    freq_hz,
                    flight,
                    tail,
                    label,
                    text,
                    signal_db,
                }) = serde_json::from_str::<EdgeTextMsg>(&txt)
                {
                    let msg = AviationMessage {
                        id: Uuid::new_v4().to_string(),
                        protocol,
                        channel_id,
                        freq_hz,
                        timestamp: Utc::now(),
                        flight,
                        tail,
                        label,
                        text,
                        signal_db,
                    };
                    state.publish_aviation_msg(msg);
                }
            }
            Ok(AxumMsg::Close(_)) | Err(_) => break,
            _ => {}
        }
    }

    if dev_rt.remote_conn_gen.load(Ordering::Acquire) == my_gen {
        dev_rt.remote_online.store(false, Ordering::Release);
        *dev_rt.backend_name.write() = "OAW-Link (offline)".to_string();
    }
    tracing::warn!(device_id = %device_id, gen = my_gen, "OAW-Link edge node disconnected");
}

/// Edge-side runner (`openairwave --edge <ws://hub/ws/edge> --device-id <id> <config.toml>`).
/// Runs local SDR + GPU/CPU DSP + ACARS/VDL2 decoders and streams compact OAW-Link v1 frames to the Hub.
pub async fn run_edge_client(
    cfg_path: PathBuf,
    hub_ws_url: String,
    device_id_override: Option<String>,
    token: Option<String>,
) -> Result<()> {
    let base_cfg = AppConfig::load(&cfg_path)
        .with_context(|| format!("Failed to load edge config {}", cfg_path.display()))?;

    let local_dev = if let Some(ref wanted) = device_id_override {
        base_cfg
            .devices
            .iter()
            .find(|d| &d.id == wanted)
            .cloned()
            .ok_or_else(|| anyhow!("Device '{wanted}' not found in {}", cfg_path.display()))?
    } else {
        base_cfg
            .devices
            .iter()
            .find(|d| d.enabled)
            .cloned()
            .ok_or_else(|| anyhow!("No enabled device found in {}", cfg_path.display()))?
    };

    let device_id = local_dev.id.clone();
    let audio_sr = base_cfg.dsp.audio_sample_rate;

    let mut backoff = Duration::from_secs(1);
    loop {
        tracing::info!(
            device_id = %device_id,
            hub = %hub_ws_url,
            "Connecting to OpenAirwave Hub via OAW-Link v1..."
        );
        let mut ws_req = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
            hub_ws_url.as_str(),
        )?;
        if let Some(ref tok) = token {
            if !tok.is_empty() {
                if let Ok(hdr_val) = format!("Bearer {tok}").parse() {
                    ws_req.headers_mut().insert("Authorization", hdr_val);
                }
            }
        }
        let ws_stream = match tokio_tungstenite::connect_async(ws_req).await {
            Ok((ws, _)) => {
                backoff = Duration::from_secs(1);
                ws
            }
            Err(e) => {
                tracing::warn!(error = %e, retry_secs = backoff.as_secs(), "OAW-Link connect failed");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
        };

        let (mut ws_tx, mut ws_rx) = ws_stream.split();

        // 1. Send Hello
        let hello = EdgeTextMsg::Hello {
            protocol: "oaw-link/1".to_string(),
            device_id: device_id.clone(),
            backend: format!("{} / {}", local_dev.driver, base_cfg.dsp.backend),
            center_freq_hz: local_dev.center_freq_hz,
            sample_rate_hz: local_dev.sample_rate_hz,
            audio_sample_rate: audio_sr,
        };
        if ws_tx
            .send(TungMsg::Text(serde_json::to_string(&hello)?.into()))
            .await
            .is_err()
        {
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(5));
            continue;
        }

        // 2. Receive SyncChannels from Hub
        let synced_channels = match tokio::time::timeout(Duration::from_secs(8), ws_rx.next()).await
        {
            Ok(Some(Ok(TungMsg::Text(txt)))) => match serde_json::from_str::<EdgeTextMsg>(&txt) {
                Ok(EdgeTextMsg::SyncChannels { channels, .. }) => channels,
                other => {
                    tracing::warn!("Unexpected initial message from Hub: {other:?}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            },
            _ => {
                tracing::warn!("Timed out waiting for sync_channels from Hub");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        tracing::info!(
            device_id = %device_id,
            channels = synced_channels.len(),
            "Received sync_channels from Hub; starting local edge DSP"
        );

        // 3. Build an ephemeral local AppConfig for this single edge SDR (no local recording, no STT/LLM/ADSB)
        let mut edge_cfg = base_cfg.clone();
        edge_cfg.server.db_path = ":memory:".to_string();
        edge_cfg.stt.enabled = false;
        edge_cfg.llm.enabled = false;
        edge_cfg.adsb.enabled = false;
        let mut edge_dev = local_dev.clone();
        edge_dev.enabled = true;
        edge_dev.diversity_parent_id = None;
        edge_dev.auto_scan = false;
        edge_cfg.devices = vec![edge_dev];
        edge_cfg.channels = synced_channels
            .iter()
            .map(|c| PinnedChannelConfig {
                id: c.channel_id.clone(),
                name: c.name.clone(),
                device_id: device_id.clone(),
                freq_hz: c.freq_hz,
                mode: c.mode,
                bandwidth_hz: Some(c.bandwidth_hz),
                squelch_db: c.squelch_db,
                record: false,
                stt_enabled: false,
                stt_prompt: None,
                rtmp_url: None,
                tcp_bind: None,
            })
            .collect();

        let edge_state = match OpenAirwaveState::start(edge_cfg, tokio::runtime::Handle::current()) {
            Ok(st) => st,
            Err(e) => {
                tracing::error!(device_id = %device_id, error = %e, retry_secs = backoff.as_secs(), "Failed to start local edge DSP; retrying");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
        };
        // Wait for the edge DSP thread to finish Vulkan/CPU init and register pinned_audio senders
        let analog_ids: Vec<String> = synced_channels
            .iter()
            .filter(|c| !c.mode.is_digital())
            .map(|c| c.channel_id.clone())
            .collect();
        let wait_start = Instant::now();
        while !analog_ids.is_empty() && wait_start.elapsed() < Duration::from_secs(5) {
            let ready = {
                let map = edge_state.pinned_audio.read();
                analog_ids.iter().all(|id| map.contains_key(id))
            };
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut wf_rx = edge_state.wf_tx.subscribe();
        let mut av_rx = edge_state.aviation_tx.subscribe();

        // Subscribe to all analog channel pinned_audio streams and collect into a unified mpsc channel
        let (aud_tx, mut aud_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1024);
        let chunk_len = ((audio_sr as usize) / 50).max(1); // 20 ms
        let mut forwarder_handles = Vec::new();

        for spec in &synced_channels {
            if spec.mode.is_digital() {
                continue;
            }
            let Some(rx) = edge_state
                .pinned_audio
                .read()
                .get(&spec.channel_id)
                .map(|tx| tx.subscribe())
            else {
                tracing::warn!(channel_id = %spec.channel_id, "Edge pinned_audio sender not ready after 5s; skipping channel");
                continue;
            };
            let st_c = Arc::clone(&edge_state);
            let ch_id = spec.channel_id.clone();
            let slot = spec.slot;
            let tx_c = aud_tx.clone();
            forwarder_handles.push(tokio::spawn(async move {
                let mut rx = rx;
                let mut fifo: Vec<f32> = Vec::with_capacity(chunk_len * 2);
                let mut hangover_ticks: u8 = 0;
                loop {
                    match rx.recv().await {
                        Ok(samples) => {
                            fifo.extend_from_slice(&samples);
                            while fifo.len() >= chunk_len {
                                let chunk: Vec<f32> = fifo.drain(..chunk_len).collect();
                                let (sig, snr, open) = st_c
                                    .channel_metrics
                                    .read()
                                    .get(&ch_id)
                                    .copied()
                                    .unwrap_or((-120.0, 0.0, false));
                                if open {
                                    hangover_ticks = 12; // 240 ms smooth tail
                                } else if hangover_ticks > 0 {
                                    hangover_ticks -= 1;
                                }
                                let payload = if open || hangover_ticks > 0 {
                                    Some(chunk.as_slice())
                                } else {
                                    None // Squelch closed: send 21-byte telemetry header only!
                                };
                                let frame = encode_audio_frame(
                                    slot,
                                    open,
                                    true,
                                    sig,
                                    snr,
                                    now_unix_ms(),
                                    payload,
                                );
                                match tx_c.try_send(frame) {
                                    Ok(()) => {}
                                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                                        // Transient WAN/Wi-Fi stall: drop this 20 ms frame and keep forwarder alive
                                    }
                                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                        return;
                                    }
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }));
        }

        // 4. Multiplex Waterfall + Squelch-gated Audio + Decoded Aviation over WebSocket
        let mut bytes_sent_window: u64 = 0;
        let mut wf_frames_window: u64 = 0;
        let mut aud_pcm_frames_window: u64 = 0;
        let mut aud_meta_frames_window: u64 = 0;
        let mut av_msgs_window: u64 = 0;
        let mut stats_tick = tokio::time::interval(Duration::from_secs(10));
        stats_tick.tick().await;
        let mut win_start = Instant::now();

        loop {
            tokio::select! {
                _ = stats_tick.tick() => {
                    let secs = win_start.elapsed().as_secs_f64().max(0.1);
                    let kbps = (bytes_sent_window as f64 * 8.0) / (secs * 1000.0);
                    tracing::info!(
                        device_id = %device_id,
                        tx_kbps = format!("{kbps:.1}"),
                        wf_fps = format!("{:.1}", wf_frames_window as f64 / secs),
                        pcm_frames = aud_pcm_frames_window,
                        meta_only_frames = aud_meta_frames_window,
                        aviation_msgs = av_msgs_window,
                        "OAW-Link edge TX telemetry"
                    );
                    bytes_sent_window = 0;
                    wf_frames_window = 0;
                    aud_pcm_frames_window = 0;
                    aud_meta_frames_window = 0;
                    av_msgs_window = 0;
                    win_start = Instant::now();
                }
                wf = wf_rx.recv() => {
                    if let Ok(pkt) = wf {
                        if pkt.device_id == device_id {
                            let bin = encode_waterfall_frame(pkt.center_freq_hz, pkt.sample_rate_hz, &pkt.bins_u8);
                            bytes_sent_window += bin.len() as u64;
                            wf_frames_window += 1;
                            if ws_tx.send(TungMsg::Binary(bin.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                av = av_rx.recv() => {
                    if let Ok(msg) = av {
                        let ev = EdgeTextMsg::Aviation {
                            protocol: msg.protocol,
                            channel_id: msg.channel_id,
                            freq_hz: msg.freq_hz,
                            flight: msg.flight,
                            tail: msg.tail,
                            label: msg.label,
                            text: msg.text,
                            signal_db: msg.signal_db,
                        };
                        if let Ok(txt) = serde_json::to_string(&ev) {
                            bytes_sent_window += txt.len() as u64;
                            av_msgs_window += 1;
                            if ws_tx.send(TungMsg::Text(txt.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                Some(aud_bin) = aud_rx.recv() => {
                    bytes_sent_window += aud_bin.len() as u64;
                    if aud_bin.len() > AUDIO_HDR_LEN {
                        aud_pcm_frames_window += 1;
                    } else {
                        aud_meta_frames_window += 1;
                    }
                    if ws_tx.send(TungMsg::Binary(aud_bin.into())).await.is_err() {
                        break;
                    }
                }
                incoming = ws_rx.next() => {
                    match incoming {
                        Some(Ok(TungMsg::Close(_))) | Some(Err(_)) | None => break,
                        _ => {}
                    }
                }
            }
        }

        for h in forwarder_handles {
            h.abort();
        }
        edge_state.shutdown();
        tracing::warn!(device_id = %device_id, "OAW-Link connection closed; reconnecting in 2s...");
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_oaw_link_binary_frames() {
        let wf = encode_waterfall_frame(126_000_000, 16_000_000, &[10, 20, 30, 40]);
        let (cf, sr, bins) = decode_waterfall_frame(&wf).unwrap();
        assert_eq!(cf, 126_000_000);
        assert_eq!(sr, 16_000_000);
        assert_eq!(bins, vec![10, 20, 30, 40]);

        // Open squelch with PCM payload
        let aud = encode_audio_frame(7, true, true, -55.5, 18.2, 123456789, Some(&[0.0, 0.5, -0.5]));
        let dec = decode_audio_frame(&aud).unwrap();
        assert_eq!(dec.slot, 7);
        assert_eq!(dec.flags & FLAG_SQUELCH_OPEN, FLAG_SQUELCH_OPEN);
        assert_eq!(dec.flags & FLAG_HAS_AUDIO, FLAG_HAS_AUDIO);
        assert!((dec.signal_db - (-55.5)).abs() < 1e-4);
        assert!((dec.snr_db - 18.2).abs() < 1e-4);
        assert_eq!(dec.ts_ms, 123456789);
        assert_eq!(dec.samples_f32.len(), 3);
        assert!((dec.samples_f32[1] - 0.5).abs() < 0.001);

        // Muted squelch with empty payload (21 bytes total!)
        let muted = encode_audio_frame(3, false, true, -90.0, 1.0, 999, None);
        assert_eq!(muted.len(), AUDIO_HDR_LEN);
        let dec_m = decode_audio_frame(&muted).unwrap();
        assert_eq!(dec_m.slot, 3);
        assert_eq!(dec_m.flags & FLAG_SQUELCH_OPEN, 0);
        assert!(dec_m.samples_f32.is_empty());
    }
}
