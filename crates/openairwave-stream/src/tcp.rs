use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::broadcast;

/// Raw PCM16LE TCP audio broadcaster for a pinned channel.
/// Any client (e.g. `nc host 9101 | aplay -f S16_LE -r 24000 -c 1` or ffmpeg) can connect and listen live.
pub struct TcpBroadcasterHandle {
    pub bind_addr: String,
    pub clients: Arc<AtomicUsize>,
}

impl TcpBroadcasterHandle {
    pub fn spawn(
        channel_id: String,
        bind_addr: String,
        audio_tx: broadcast::Sender<Vec<f32>>,
    ) -> Self {
        let clients = Arc::new(AtomicUsize::new(0));
        let clients_clone = Arc::clone(&clients);
        let addr_clone = bind_addr.clone();

        tokio::spawn(async move {
            let listener = match TcpListener::bind(&addr_clone).await {
                Ok(l) => l,
                Err(e) => {
                    tracing::error!(channel = %channel_id, addr = %addr_clone, "Failed to bind TCP stream: {e:#}");
                    return;
                }
            };
            tracing::info!(channel = %channel_id, addr = %addr_clone, "TCP PCM16LE audio broadcaster listening");

            loop {
                match listener.accept().await {
                    Ok((mut stream, peer)) => {
                        let _ = stream.set_nodelay(true);
                        let mut rx = audio_tx.subscribe();
                        let counter = Arc::clone(&clients_clone);
                        let ch_id = channel_id.clone();
                        counter.fetch_add(1, Ordering::Relaxed);
                        tracing::info!(channel = %ch_id, %peer, "TCP stream client connected");

                        tokio::spawn(async move {
                            let mut bytes = Vec::with_capacity(4096);
                            loop {
                                let samples = match rx.recv().await {
                                    Ok(s) => s,
                                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                    Err(broadcast::error::RecvError::Closed) => break,
                                };
                                bytes.clear();
                                for &s in &samples {
                                    let pcm = (s * 32767.0).clamp(-32768.0, 32767.0) as i16;
                                    bytes.extend_from_slice(&pcm.to_le_bytes());
                                }
                                if stream.write_all(&bytes).await.is_err() {
                                    break;
                                }
                            }
                            counter.fetch_sub(1, Ordering::Relaxed);
                        });
                    }
                    Err(e) => {
                        tracing::warn!(channel = %channel_id, "TCP accept error: {e:#}");
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                }
            }
        });

        Self { bind_addr, clients }
    }
}
