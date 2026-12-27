use anyhow::{anyhow, Result};
use bytes::Bytes;
use rml_rtmp::handshake::{Handshake, HandshakeProcessResult, PeerType};
use rml_rtmp::sessions::{
    ClientSession, ClientSessionConfig, ClientSessionEvent, ClientSessionResult, PublishRequestType,
};
use rml_rtmp::time::RtmpTimestamp;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;

/// Native Rust RTMP audio publisher for a pinned channel.
/// Publishes uncompressed 16-bit LE mono PCM audio inside FLV audio tags (SoundFormat=3, 22kHz/44kHz compatible)
/// with automatic reconnection and continuous silence keepalive when squelch is closed.
pub struct RtmpPublisherHandle {
    pub rtmp_url: String,
    pub connected: Arc<AtomicBool>,
}

impl RtmpPublisherHandle {
    pub fn spawn(
        channel_id: String,
        rtmp_url: String,
        sample_rate: u32,
        mut audio_rx: broadcast::Receiver<Vec<f32>>,
    ) -> Self {
        let connected = Arc::new(AtomicBool::new(false));
        let conn_clone = Arc::clone(&connected);
        let url_clone = rtmp_url.clone();

        tokio::spawn(async move {
            loop {
                match run_rtmp_session(
                    &channel_id,
                    &url_clone,
                    sample_rate,
                    &mut audio_rx,
                    &conn_clone,
                )
                .await
                {
                    Ok(()) => break,
                    Err(e) => {
                        conn_clone.store(false, Ordering::Relaxed);
                        tracing::warn!(channel = %channel_id, url = %url_clone, "RTMP disconnected ({e:#}); retrying in 5s");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    }
                }
            }
        });

        Self {
            rtmp_url,
            connected,
        }
    }
}

fn parse_rtmp_url(url: &str) -> Result<(String, String, String)> {
    let stripped = url
        .strip_prefix("rtmp://")
        .ok_or_else(|| anyhow!("RTMP URL must start with rtmp://"))?;
    let parts: Vec<&str> = stripped.splitn(3, '/').collect();
    if parts.len() < 3 {
        return Err(anyhow!(
            "RTMP URL must have format rtmp://host[:port]/app/stream_key"
        ));
    }
    let host_port = if parts[0].contains(':') {
        parts[0].to_string()
    } else {
        format!("{}:1935", parts[0])
    };
    Ok((host_port, parts[1].to_string(), parts[2].to_string()))
}

async fn run_rtmp_session(
    channel_id: &str,
    rtmp_url: &str,
    sample_rate: u32,
    audio_rx: &mut broadcast::Receiver<Vec<f32>>,
    connected: &Arc<AtomicBool>,
) -> Result<()> {
    let (addr, app, stream_key) = parse_rtmp_url(rtmp_url)?;
    let mut socket = TcpStream::connect(&addr).await?;
    socket.set_nodelay(true)?;

    // 1. RTMP Handshake
    let mut handshake = Handshake::new(PeerType::Client);
    let c0_c1 = handshake
        .generate_outbound_p0_and_p1()
        .map_err(|e| anyhow!("RTMP handshake init failed: {e:?}"))?;
    socket.write_all(&c0_c1).await?;

    let mut buf = [0u8; 4096];
    let leftover = loop {
        let n = socket.read(&mut buf).await?;
        if n == 0 {
            return Err(anyhow!("EOF during RTMP handshake"));
        }
        match handshake
            .process_bytes(&buf[..n])
            .map_err(|e| anyhow!("RTMP handshake error: {e:?}"))?
        {
            HandshakeProcessResult::InProgress { response_bytes } => {
                if !response_bytes.is_empty() {
                    socket.write_all(&response_bytes).await?;
                }
            }
            HandshakeProcessResult::Completed {
                response_bytes,
                remaining_bytes,
            } => {
                if !response_bytes.is_empty() {
                    socket.write_all(&response_bytes).await?;
                }
                break remaining_bytes;
            }
        }
    };

    // 2. RTMP ClientSession connect & publish
    let config = ClientSessionConfig::new();
    let (mut session, initial_results) =
        ClientSession::new(config).map_err(|e| anyhow!("ClientSession::new failed: {e:?}"))?;
    flush_results(&mut socket, initial_results).await?;

    let connect_res = session
        .request_connection(app.clone())
        .map_err(|e| anyhow!("request_connection failed: {e:?}"))?;
    flush_results(&mut socket, vec![connect_res]).await?;

    let mut publishing = false;
    if !leftover.is_empty() {
        let res = session
            .handle_input(&leftover)
            .map_err(|e| anyhow!("handle_input failed: {e:?}"))?;
        publishing = process_events(&mut socket, &mut session, res, &stream_key, publishing).await?;
    }

    // Wait until Publish starts
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !publishing {
        let n = tokio::time::timeout_at(deadline, socket.read(&mut buf)).await??;
        if n == 0 {
            return Err(anyhow!("EOF waiting for RTMP publish confirmation"));
        }
        let res = session
            .handle_input(&buf[..n])
            .map_err(|e| anyhow!("handle_input failed: {e:?}"))?;
        publishing = process_events(&mut socket, &mut session, res, &stream_key, publishing).await?;
    }

    connected.store(true, Ordering::Relaxed);
    tracing::info!(channel = %channel_id, url = %rtmp_url, "Native RTMP audio stream publishing");

    // 3. Stream FLV Linear PCM LE audio frames continuously
    // FLV AudioTagHeader byte:
    // SoundFormat = 3 (Linear PCM, little endian) << 4 = 0x30
    // SoundRate = 2 (22 kHz) << 2 = 0x08
    // SoundSize = 1 (16-bit) << 1 = 0x02
    // SoundType = 0 (Mono) = 0x00
    // => 0x3A
    let header_byte: u8 = 0x3A;
    let out_sr: f64 = 22_050.0;
    let in_sr: f64 = sample_rate.max(1) as f64;
    let step: f64 = in_sr / out_sr;
    let mut resamp_phase: f64 = 0.0;
    let mut prev_s: f32 = 0.0;
    let mut total_out_samples: u64 = 0;

    loop {
        tokio::select! {
            recv = audio_rx.recv() => {
                match recv {
                    Ok(samples) => {
                        let mut payload = Vec::with_capacity(1 + samples.len() * 2);
                        payload.push(header_byte);
                        let mut out_count = 0u64;
                        for &s in &samples {
                            while resamp_phase < 1.0 {
                                let interp = prev_s + (s - prev_s) * (resamp_phase as f32);
                                let pcm = (interp * 32767.0).clamp(-32768.0, 32767.0) as i16;
                                payload.extend_from_slice(&pcm.to_le_bytes());
                                out_count += 1;
                                resamp_phase += step;
                            }
                            resamp_phase -= 1.0;
                            prev_s = s;
                        }
                        if out_count > 0 {
                            let timestamp_ms = (total_out_samples * 1000) / (out_sr as u64);
                            let ts = RtmpTimestamp::new(timestamp_ms as u32);
                            let res = session
                                .publish_audio_data(Bytes::from(payload), ts, true)
                                .map_err(|e| anyhow!("publish_audio_data failed: {e:?}"))?;
                            flush_results(&mut socket, vec![res]).await?;
                            total_out_samples = total_out_samples.saturating_add(out_count);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            read_res = socket.read(&mut buf) => {
                let n = read_res?;
                if n == 0 {
                    return Err(anyhow!("RTMP server closed connection"));
                }
                let res = session
                    .handle_input(&buf[..n])
                    .map_err(|e| anyhow!("handle_input failed: {e:?}"))?;
                flush_results(&mut socket, res).await?;
            }
        }
    }
}

async fn flush_results(socket: &mut TcpStream, results: Vec<ClientSessionResult>) -> Result<()> {
    for r in results {
        if let ClientSessionResult::OutboundResponse(pkt) = r {
            socket.write_all(&pkt.bytes).await?;
        }
    }
    Ok(())
}

async fn process_events(
    socket: &mut TcpStream,
    session: &mut ClientSession,
    results: Vec<ClientSessionResult>,
    stream_key: &str,
    mut publishing: bool,
) -> Result<bool> {
    for r in results {
        match r {
            ClientSessionResult::OutboundResponse(pkt) => {
                socket.write_all(&pkt.bytes).await?;
            }
            ClientSessionResult::RaisedEvent(evt) => match evt {
                ClientSessionEvent::ConnectionRequestAccepted => {
                    let pub_res = session
                        .request_publishing(stream_key.to_string(), PublishRequestType::Live)
                        .map_err(|e| anyhow!("request_publishing failed: {e:?}"))?;
                    flush_results(socket, vec![pub_res]).await?;
                }
                ClientSessionEvent::PublishRequestAccepted => {
                    publishing = true;
                }
                ClientSessionEvent::ConnectionRequestRejected { description } => {
                    return Err(anyhow!("RTMP connect rejected: {description}"));
                }
                _ => {}
            },
            _ => {}
        }
    }
    Ok(publishing)
}
