mod db;
mod engine;
mod oaw_link;

use anyhow::Result;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{delete, get, post},
    Json, Router,
};
use engine::{DynamicListener, OpenAirwaveState};
use futures_util::{SinkExt, StreamExt};
use openairwave_core::{
    AppConfig, DemodMode, DeviceConfig, DspConfig, PinnedChannelConfig, ServerConfig, SttConfig,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;
use tower_http::services::ServeDir;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum AuthRole {
    Guest,
    Listener,
    Admin,
}

#[derive(Clone, Serialize)]
struct FlightRouteInfo {
    callsign: String,
    iata: Option<String>,
    airline: Option<String>,
    origin_iata: Option<String>,
    origin_city: Option<String>,
    dest_iata: Option<String>,
    dest_city: Option<String>,
}

#[derive(Clone)]
struct AppCtx {
    state: Arc<OpenAirwaveState>,
    rec_dir: PathBuf,
    cfg_path: PathBuf,
    sessions: Arc<RwLock<HashMap<String, (AuthRole, std::time::Instant)>>>,
    /// Login brute-force throttle: `(failed_attempts_in_window, window_start)`.
    login_failures: Arc<parking_lot::Mutex<(u32, std::time::Instant)>>,
    /// Ephemeral admin password (from env var or auto-generated) — NEVER serialized to openairwave.toml!
    ephemeral_admin_pw: Option<String>,
    /// True when `ephemeral_admin_pw` came from `OPENAIRWAVE_ADMIN_PASSWORD` (takes precedence over TOML).
    env_pw_override: bool,
    /// Broadcasts revoked session tokens (or `"*"` on password change) so WS handlers immediately drop VFO slots.
    revoke_tx: broadcast::Sender<String>,
    /// In-memory cache of callsign -> origin/destination route (from adsbdb.com).
    route_cache: Arc<RwLock<HashMap<String, Option<FlightRouteInfo>>>>,
    /// In-memory 10-minute TTL cache for airport METAR weather (`icao_key -> (fetched_at, airports_json)`).
    weather_cache: Arc<RwLock<HashMap<String, (std::time::Instant, Vec<serde_json::Value>)>>>,
    route_http: reqwest::Client,
    /// Limits concurrent wideband IQ ring-buffer captures to 1 so clicks cannot saturate CPU.
    capture_sem: Arc<tokio::sync::Semaphore>,
    /// Cooldown timestamp preventing rapid capture spam.
    capture_last: Arc<parking_lot::Mutex<Option<std::time::Instant>>>,
    /// Serializes config mutations + atomic TOML persistence so concurrent admin writes never reorder.
    config_save_lock: Arc<parking_lot::Mutex<()>>,
}

impl AppCtx {
    fn role_from_token(&self, tok: Option<&str>) -> AuthRole {
        if let Some(t) = tok {
            if let Some(&(role, created_at)) = self.sessions.read().get(t) {
                if created_at.elapsed() < std::time::Duration::from_secs(604_800) {
                    return role;
                }
            }
        }
        AuthRole::Guest
    }

    fn role_from_headers(&self, headers: &HeaderMap) -> AuthRole {
        let tok = extract_token(headers);
        self.role_from_token(tok.as_deref())
    }

    fn is_admin(&self, headers: &HeaderMap) -> bool {
        self.role_from_headers(headers) == AuthRole::Admin
    }

    fn effective_admin_password(&self) -> String {
        if self.env_pw_override {
            return self.ephemeral_admin_pw.clone().unwrap_or_default();
        }
        let cfg_pw = self.state.config.read().server.admin_password.clone();
        if !cfg_pw.trim().is_empty() {
            cfg_pw
        } else {
            self.ephemeral_admin_pw.clone().unwrap_or_default()
        }
    }

    fn can_listen_token(&self, tok: Option<&str>) -> bool {
        let req_login = self.state.config.read().server.require_login_for_audio;
        if !req_login {
            return true;
        }
        matches!(self.role_from_token(tok), AuthRole::Listener | AuthRole::Admin)
    }

    fn can_listen(&self, headers: &HeaderMap) -> bool {
        let tok = extract_token(headers);
        self.can_listen_token(tok.as_deref())
    }

    fn save_config(&self) -> Result<()> {
        let cfg = self.state.config.read().clone();
        let serialized = toml::to_string_pretty(&cfg)?;
        let tmp_name = format!(
            "{}.{}.tmp",
            self.cfg_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("openairwave.toml"),
            &Uuid::new_v4().to_string()[..8]
        );
        let tmp_path = self.cfg_path.with_file_name(tmp_name);
        {
            let mut f = std::fs::File::create(&tmp_path)?;
            use std::io::Write;
            f.write_all(serialized.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp_path, &self.cfg_path)?;
        Ok(())
    }
}

fn extract_token(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(tok) = auth.strip_prefix("Bearer ") {
            return Some(tok.trim().to_string());
        }
    }
    if let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie.split(';') {
            let p = part.trim();
            if let Some(val) = p.strip_prefix("oaw_session=") {
                return Some(val.to_string());
            }
        }
    }
    None
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,wgpu_core=warn,wgpu_hal=warn,naga=warn")),
        )
        .init();

    // Support `--edge <ws://hub:port/ws/edge> [--device-id <id>] [--token <pw>] [config.toml]`
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.iter().any(|a| a == "--edge") {
        let mut hub_url: Option<String> = None;
        let mut device_id: Option<String> = None;
        let mut token: Option<String> = None;
        let mut cfg_path = "config/openairwave.toml".to_string();
        let mut i = 0;
        while i < raw_args.len() {
            match raw_args[i].as_str() {
                "--edge" => {
                    i += 1;
                    if i < raw_args.len() {
                        hub_url = Some(raw_args[i].clone());
                    }
                }
                "--device-id" => {
                    i += 1;
                    if i < raw_args.len() {
                        device_id = Some(raw_args[i].clone());
                    }
                }
                "--token" => {
                    i += 1;
                    if i < raw_args.len() {
                        token = Some(raw_args[i].clone());
                    }
                }
                other if !other.starts_with('-') => {
                    cfg_path = other.to_string();
                }
                _ => {}
            }
            i += 1;
        }
        let hub_ws = hub_url.ok_or_else(|| anyhow::anyhow!("--edge requires a Hub ws:// URL"))?;
        let eff_token = token.or_else(|| {
            std::env::var("OAW_EDGE_TOKEN")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
        return oaw_link::run_edge_client(PathBuf::from(cfg_path), hub_ws, device_id, eff_token).await;
    }

    let cfg_path_str = raw_args
        .into_iter()
        .find(|a| !a.starts_with('-'))
        .unwrap_or_else(|| "config/openairwave.toml".to_string());
    let config = AppConfig::load(&cfg_path_str)?;
    let env_pw = std::env::var("OPENAIRWAVE_ADMIN_PASSWORD")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let (ephemeral_admin_pw, env_pw_override) = if let Some(pw) = env_pw {
        (Some(pw), true)
    } else if config.server.admin_password.trim().is_empty() {
        let generated = format!("oaw-{}", &Uuid::new_v4().to_string()[..12]);
        tracing::warn!(
            admin_password = %generated,
            "No admin_password configured; generated temporary per-start admin password for this run"
        );
        (Some(generated), false)
    } else {
        (None, false)
    };
    let (revoke_tx, _) = broadcast::channel::<String>(64);

    let bind_addr = config.server.bind_addr.clone();
    let web_dir = PathBuf::from(&config.server.web_dir);
    let rec_dir = PathBuf::from(&config.server.recordings_dir);

    tracing::info!(
        config = %cfg_path_str,
        bind = %bind_addr,
        devices = config.devices.iter().filter(|d| d.enabled).count(),
        channels = config.channels.len(),
        "Starting OpenAirwave SDR Platform"
    );

    let state = OpenAirwaveState::start(config, tokio::runtime::Handle::current())?;
    let route_http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()?;
    let ctx = AppCtx {
        state,
        rec_dir,
        cfg_path: PathBuf::from(cfg_path_str),
        sessions: Arc::new(RwLock::new(HashMap::new())),
        login_failures: Arc::new(parking_lot::Mutex::new((0, std::time::Instant::now()))),
        ephemeral_admin_pw,
        env_pw_override,
        revoke_tx,
        route_cache: Arc::new(RwLock::new(HashMap::new())),
        weather_cache: Arc::new(RwLock::new(HashMap::new())),
        route_http,
        capture_sem: Arc::new(tokio::sync::Semaphore::new(1)),
        capture_last: Arc::new(parking_lot::Mutex::new(None)),
        config_save_lock: Arc::new(parking_lot::Mutex::new(())),
    };

    let app = Router::new()
        .route("/api/health", get(api_health))
        .route("/api/auth/me", get(api_auth_me))
        .route("/api/auth/login", post(api_auth_login))
        .route("/api/auth/logout", post(api_auth_logout))
        .route("/api/quota", get(api_quota))
        .route("/api/profile", get(api_profile))
        .route("/api/devices", get(api_devices))
        .route("/api/channels", get(api_channels))
        .route("/api/recordings", get(api_recordings))
        .route("/api/recordings-at", get(api_recording_at))
        .route("/api/recordings-capture", post(api_recording_capture))
        .route("/api/recordings/{*file_name}", get(api_recording_file))
        .route("/api/transcripts", get(api_transcripts))
        .route("/api/transcripts/{id}", post(api_update_transcript))
        .route("/api/aviation", get(api_aviation))
        .route("/api/db/stats", get(api_db_stats))
        .route("/api/flights/history", get(api_flights_history))
        .route("/api/vdl2/stats", get(api_vdl2_stats))
        .route("/api/adsb", get(api_adsb))
        .route("/api/weather", get(api_weather))
        .route("/api/route/{callsign}", get(api_flight_route))
        .route("/api/discovered", get(api_discovered))
        .route("/api/streams", get(api_streams))
        .route("/api/stt/config", get(api_stt_config))
        .route("/metrics", get(api_metrics))
        // Admin-only full configuration console APIs
        .route("/api/admin/config", get(api_admin_config))
        .route("/api/admin/server-dsp", post(api_admin_update_server_dsp))
        .route("/api/admin/stt", post(api_admin_update_stt))
        .route("/api/admin/llm", post(api_admin_update_llm))
        .route("/api/admin/adsb", post(api_admin_update_adsb))
        .route("/api/admin/devices", post(api_admin_upsert_device))
        .route("/api/admin/devices/{id}", delete(api_admin_delete_device))
        .route("/api/admin/channels", post(api_admin_upsert_channel))
        .route("/api/admin/channels/reorder", post(api_admin_reorder_channels))
        .route("/api/admin/channels/{id}", delete(api_admin_delete_channel))
        .route("/api/admin/probe-sdr", get(api_admin_probe_sdr))
        .route("/api/admin/export", get(api_admin_export_toml))
        .route("/api/admin/dataset/export", get(api_admin_export_dataset))
        .route("/ws/radio", get(ws_radio_handler))
        .route("/ws/events", get(ws_events_handler))
        .route("/ws/edge", get(ws_edge_handler))
        .fallback_service(ServeDir::new(web_dir).append_index_html_on_directories(true))
        .with_state(ctx.clone());

    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    tracing::info!("OpenAirwave Cockpit UI ready at http://{bind_addr}");
    let shutdown_state = Arc::clone(&ctx.state);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let ctrl_c = async {
                let _ = tokio::signal::ctrl_c().await;
            };
            #[cfg(unix)]
            let terminate = async {
                if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                    sig.recv().await;
                }
            };
            #[cfg(not(unix))]
            let terminate = std::future::pending::<()>();
            tokio::select! {
                _ = ctrl_c => {},
                _ = terminate => {},
            }
            tracing::info!("Shutdown signal received; releasing SDR hardware cleanly...");
            shutdown_state.shutdown();
        })
        .await?;
    Ok(())
}

async fn api_health() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok", "product": "OpenAirwave" }))
}

async fn api_auth_me(State(ctx): State<AppCtx>, headers: HeaderMap) -> impl IntoResponse {
    let role = ctx.role_from_headers(&headers);
    let req_login = ctx.state.config.read().server.require_login_for_audio;
    Json(serde_json::json!({
        "role": role,
        "can_listen": ctx.can_listen(&headers),
        "is_admin": role == AuthRole::Admin,
        "require_login_for_audio": req_login,
    }))
}

#[derive(Deserialize)]
struct LoginReq {
    password: String,
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut diff = ab.len() ^ bb.len();
    for i in 0..ab.len().min(bb.len()) {
        diff |= (ab[i] ^ bb[i]) as usize;
    }
    diff == 0
}

async fn api_auth_login(
    State(ctx): State<AppCtx>,
    Json(req): Json<LoginReq>,
) -> impl IntoResponse {
    {
        let mut f = ctx.login_failures.lock();
        if f.1.elapsed() >= std::time::Duration::from_secs(60) {
            *f = (0, std::time::Instant::now());
        } else if f.0 >= 10 {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(serde_json::json!({ "ok": false, "error": "Too many failed login attempts; retry in 1 minute" })),
            )
                .into_response();
        }
    }
    let (cfg_admin_pw, listener_pw) = {
        let s = &ctx.state.config.read().server;
        (s.admin_password.clone(), s.listener_password.clone())
    };
    // Precedence: OPENAIRWAVE_ADMIN_PASSWORD env > persisted TOML admin_password > temporary per-start password
    let effective_admin_pw = if ctx.env_pw_override {
        ctx.ephemeral_admin_pw.clone().unwrap_or_default()
    } else if !cfg_admin_pw.trim().is_empty() {
        cfg_admin_pw
    } else {
        ctx.ephemeral_admin_pw.clone().unwrap_or_default()
    };
    let role = if !effective_admin_pw.is_empty() && ct_eq(&req.password, &effective_admin_pw) {
        AuthRole::Admin
    } else if !listener_pw.is_empty() && ct_eq(&req.password, &listener_pw) {
        AuthRole::Listener
    } else {
        let mut f = ctx.login_failures.lock();
        f.0 = f.0.saturating_add(1);
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "ok": false, "error": "Invalid password" })),
        )
            .into_response();
    };

    let token = Uuid::new_v4().to_string();
    {
        let mut sess = ctx.sessions.write();
        sess.retain(|_, (_, ts)| ts.elapsed() < std::time::Duration::from_secs(604_800));
        if sess.len() >= 256 {
            if let Some(oldest_k) = sess
                .iter()
                .filter(|(_, (r, _))| *r != AuthRole::Admin)
                .min_by_key(|(_, (_, ts))| *ts)
                .or_else(|| sess.iter().min_by_key(|(_, (_, ts))| *ts))
                .map(|(k, _)| k.clone())
            {
                sess.remove(&oldest_k);
            }
        }
        sess.insert(token.clone(), (role, std::time::Instant::now()));
    }
    let cookie = format!("oaw_session={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=604800");
    (
        StatusCode::OK,
        [(header::SET_COOKIE, cookie)],
        Json(serde_json::json!({ "ok": true, "role": role })),
    )
        .into_response()
}

async fn api_auth_logout(State(ctx): State<AppCtx>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(tok) = extract_token(&headers) {
        ctx.sessions.write().remove(&tok);
        let _ = ctx.revoke_tx.send(tok);
    }
    let cookie = "oaw_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0".to_string();
    (
        StatusCode::OK,
        [(header::SET_COOKIE, cookie)],
        Json(serde_json::json!({ "ok": true })),
    )
}

async fn api_quota(State(ctx): State<AppCtx>) -> impl IntoResponse {
    let used = ctx.state.listeners.read().len();
    let (max, disk_max_mb) = {
        let s = &ctx.state.config.read().server;
        (s.max_dynamic_listeners, s.max_recordings_mb)
    };
    let disk_used_bytes = *ctx.state.disk_used_bytes.read();
    let disk_files = *ctx.state.disk_file_count.read();
    Json(serde_json::json!({
        "dynamic_used": used,
        "dynamic_max": max,
        "disk_used_mb": (disk_used_bytes as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0,
        "disk_max_mb": disk_max_mb,
        "disk_files": disk_files,
    }))
}

async fn api_profile(State(ctx): State<AppCtx>, headers: HeaderMap) -> impl IntoResponse {
    let can_listen = ctx.can_listen(&headers);
    let cfg = ctx.state.config.read();
    let s = &cfg.server;
    Json(serde_json::json!({
        "default_device_id": s.default_device_id,
        "default_channel_id": s.default_channel_id,
        "default_colormap": s.default_colormap,
        "default_tab": s.default_tab,
        "airport_icao": if can_listen { s.airport_icao.clone() } else { String::new() },
        "station_lat": if can_listen { cfg.adsb.station_lat } else { None },
        "station_lon": if can_listen { cfg.adsb.station_lon } else { None },
    }))
}

async fn api_devices(State(ctx): State<AppCtx>) -> impl IntoResponse {
    Json(ctx.state.list_device_statuses())
}

#[derive(Serialize)]
struct PublicChannelDto {
    id: String,
    name: String,
    device_id: String,
    freq_hz: i64,
    mode: DemodMode,
    record: bool,
    stt_enabled: bool,
    has_rtmp: bool,
    has_tcp: bool,
    squelch_open: bool,
    signal_db: Option<f32>,
}

async fn api_channels(State(ctx): State<AppCtx>) -> impl IntoResponse {
    // Public DTO: intentionally strips `rtmp_url` (which may contain stream keys), `tcp_bind`, and `stt_prompt`
    let metrics = ctx.state.channel_metrics.read().clone();
    let list: Vec<PublicChannelDto> = ctx
        .state
        .config
        .read()
        .channels
        .iter()
        .map(|c| {
            let m = metrics.get(&c.id).copied();
            PublicChannelDto {
                id: c.id.clone(),
                name: c.name.clone(),
                device_id: c.device_id.clone(),
                freq_hz: c.freq_hz,
                mode: c.mode,
                record: c.record,
                stt_enabled: c.stt_enabled,
                has_rtmp: c.rtmp_url.is_some(),
                has_tcp: c.tcp_bind.is_some(),
                squelch_open: m.map(|x| x.2).unwrap_or(false),
                signal_db: m.map(|x| x.0),
            }
        })
        .collect();
    Json(list)
}

#[derive(Deserialize)]
struct HistoryQuery {
    since_secs: Option<i64>,
    before_ts: Option<String>,
    from_ts: Option<String>,
    to_ts: Option<String>,
    channel_id: Option<String>,
    flight: Option<String>,
    protocol: Option<String>,
    q: Option<String>,
    bookmarked: Option<bool>,
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn api_recordings(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Query(q): Query<HistoryQuery>,
) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!([]))).into_response();
    }
    let (recs, total) = ctx.state.db.query_recordings_search(
        q.since_secs,
        q.before_ts.as_deref(),
        q.channel_id.as_deref(),
        q.q.as_deref(),
        q.from_ts.as_deref(),
        q.to_ts.as_deref(),
        q.limit.unwrap_or(500),
        q.offset.unwrap_or(0),
    );
    (
        [(
            header::HeaderName::from_static("x-total-count"),
            total.to_string(),
        )],
        Json(recs),
    )
        .into_response()
}

#[derive(Deserialize)]
struct RecordingAtQuery {
    freq_hz: i64,
    ts: Option<String>,
    age_secs: Option<f64>,
    tol_hz: Option<i64>,
    device_id: Option<String>,
}

async fn api_recording_at(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Query(q): Query<RecordingAtQuery>,
) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!(null))).into_response();
    }
    let tol = q.tol_hz.unwrap_or(15_000).clamp(1_000, 50_000);
    let target_ts = if let Some(age) = q.age_secs.filter(|a| a.is_finite() && *a >= 0.0) {
        let clamped_ms = (age.min(86_400.0) * 1000.0) as i64;
        (chrono::Utc::now() - chrono::Duration::milliseconds(clamped_ms)).to_rfc3339()
    } else if let Some(ts) = q.ts {
        ts
    } else {
        chrono::Utc::now().to_rfc3339()
    };
    let mut rec = ctx
        .state
        .db
        .query_recording_at(q.freq_hz, &target_ts, tol, q.device_id.as_deref());
    // Fall back to cross-SDR lookup so waterfall replay on any sibling SDR finds diversity recordings
    if rec.is_none() && q.device_id.is_some() {
        rec = ctx
            .state
            .db
            .query_recording_at(q.freq_hz, &target_ts, tol, None);
    }
    Json(rec).into_response()
}

#[derive(Deserialize)]
struct CaptureRequest {
    device_id: String,
    freq_hz: i64,
    mode: Option<DemodMode>,
    age_secs: f32,
    duration_secs: Option<f32>,
    bandwidth_hz: Option<u32>,
}

async fn api_recording_capture(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Json(req): Json<CaptureRequest>,
) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "Login required" })),
        )
            .into_response();
    }
    let Ok(permit) = ctx.capture_sem.clone().try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({ "error": "Another capture is in progress" })),
        )
            .into_response();
    };
    {
        let mut last = ctx.capture_last.lock();
        if let Some(prev) = *last {
            if prev.elapsed() < std::time::Duration::from_millis(1500) {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(serde_json::json!({ "error": "Please wait a moment before capturing again" })),
                )
                    .into_response();
            }
        }
        *last = Some(std::time::Instant::now());
    }
    let state = Arc::clone(&ctx.state);
    let mode = req.mode.unwrap_or(DemodMode::Am);
    let dur = req.duration_secs.unwrap_or(6.0);
    let bw = req.bandwidth_hz.unwrap_or(10_000);
    let res = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        engine::capture_from_ringbuffer(&state, &req.device_id, req.freq_hz, mode, req.age_secs, dur, bw)
    })
    .await;
    match res {
        Ok(Ok(entry)) => Json(entry).into_response(),
        Ok(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_recording_file(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Path(file_name): Path<String>,
) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (StatusCode::UNAUTHORIZED, "Login required to play recordings").into_response();
    }
    let trimmed = file_name.trim_start_matches('/');
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return (StatusCode::BAD_REQUEST, "Invalid filename").into_response();
    }
    let rel_path = std::path::Path::new(trimmed);
    if !rel_path
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return (StatusCode::BAD_REQUEST, "Invalid filename").into_response();
    }
    let path = ctx.rec_dir.join(rel_path);
    let mime = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("wav") => "audio/wav",
        Some("ogg") | Some("opus") => "audio/ogg",
        Some("m4a") | Some("mp4") | Some("aac") => "audio/mp4",
        Some("flac") => "audio/flac",
        _ => return (StatusCode::BAD_REQUEST, "Invalid filename").into_response(),
    };
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return (StatusCode::NOT_FOUND, "Recording not found").into_response(),
    };
    let total = match file.metadata().await {
        Ok(m) => m.len() as usize,
        Err(_) => return (StatusCode::NOT_FOUND, "Recording not found").into_response(),
    };
    // Full RFC 7233 HTTP Range support reading ONLY the requested byte slice (zero full-file RAM waste)
    if let Some(range_val) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some(spec) = range_val.strip_prefix("bytes=") {
            let range_part = spec.split(',').next().unwrap_or("").trim();
            if let Some((start_s, end_s)) = range_part.split_once('-') {
                let parsed = if start_s.is_empty() {
                    end_s.parse::<usize>().ok().filter(|&n| n > 0 && total > 0).map(|n| {
                        let start = total.saturating_sub(n);
                        (start, total - 1)
                    })
                } else if end_s.is_empty() {
                    start_s.parse::<usize>().ok().filter(|&s| s < total).map(|s| (s, total - 1))
                } else {
                    match (start_s.parse::<usize>(), end_s.parse::<usize>()) {
                        (Ok(s), Ok(e)) if s < total && s <= e => Some((s, e.min(total - 1))),
                        _ => None,
                    }
                };
                if let Some((start, end)) = parsed {
                    let len = end - start + 1;
                    let mut slice = vec![0u8; len];
                    if file.seek(std::io::SeekFrom::Start(start as u64)).await.is_err()
                        || file.read_exact(&mut slice).await.is_err()
                    {
                        return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read recording range")
                            .into_response();
                    }
                    let content_range = format!("bytes {start}-{end}/{total}");
                    return (
                        StatusCode::PARTIAL_CONTENT,
                        [
                            (header::CONTENT_TYPE, mime.to_string()),
                            (header::ACCEPT_RANGES, "bytes".to_string()),
                            (header::CONTENT_RANGE, content_range),
                            (header::CONTENT_LENGTH, slice.len().to_string()),
                        ],
                        slice,
                    )
                        .into_response();
                } else {
                    return (
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        [(header::CONTENT_RANGE, format!("bytes */{total}"))],
                        Vec::<u8>::new(),
                    )
                        .into_response();
                }
            }
        }
    }
    let mut bytes = Vec::with_capacity(total);
    if file.read_to_end(&mut bytes).await.is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read recording").into_response();
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime.to_string()),
            (header::ACCEPT_RANGES, "bytes".to_string()),
            (header::CONTENT_LENGTH, total.to_string()),
        ],
        bytes,
    )
        .into_response()
}

async fn api_transcripts(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Query(q): Query<HistoryQuery>,
) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!([]))).into_response();
    }
    let (list, total) = ctx.state.db.query_transcripts_filtered(
        q.since_secs,
        q.before_ts.as_deref(),
        q.channel_id.as_deref(),
        q.flight.as_deref(),
        q.q.as_deref(),
        q.bookmarked.unwrap_or(false),
        q.from_ts.as_deref(),
        q.to_ts.as_deref(),
        q.limit.unwrap_or(2000),
        q.offset.unwrap_or(0),
    );
    (
        [(
            header::HeaderName::from_static("x-total-count"),
            total.to_string(),
        )],
        Json(list),
    )
        .into_response()
}

async fn api_aviation(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Query(q): Query<HistoryQuery>,
) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!([]))).into_response();
    }
    let (list, total) = ctx.state.db.query_aviation_filtered(
        q.since_secs,
        q.protocol.as_deref(),
        q.flight.as_deref(),
        q.q.as_deref(),
        q.before_ts.as_deref(),
        q.from_ts.as_deref(),
        q.to_ts.as_deref(),
        q.limit.unwrap_or(200),
        q.offset.unwrap_or(0),
    );
    (
        [(
            header::HeaderName::from_static("x-total-count"),
            total.to_string(),
        )],
        Json(list),
    )
        .into_response()
}

async fn api_db_stats(State(ctx): State<AppCtx>, headers: HeaderMap) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({}))).into_response();
    }
    Json(ctx.state.db.db_stats()).into_response()
}

async fn api_flights_history(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Query(q): Query<HistoryQuery>,
) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!([]))).into_response();
    }
    let (list, total) = ctx.state.db.query_flights_history(
        q.q.as_deref(),
        q.limit.unwrap_or(100),
        q.offset.unwrap_or(0),
    );
    (
        [(
            header::HeaderName::from_static("x-total-count"),
            total.to_string(),
        )],
        Json(list),
    )
        .into_response()
}

async fn api_adsb(State(ctx): State<AppCtx>, headers: HeaderMap) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({}))).into_response();
    }
    let fresh = ctx
        .state
        .adsb_updated_at
        .read()
        .map(|t| t.elapsed() <= std::time::Duration::from_secs(60))
        .unwrap_or(false);
    if !fresh {
        return Json(std::collections::HashMap::<String, openairwave_core::AdsbAircraft>::new()).into_response();
    }
    let map = ctx.state.adsb_aircraft.read().clone();
    Json(map).into_response()
}

#[derive(Deserialize)]
struct WeatherQuery {
    icao: Option<String>,
}

async fn api_weather(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Query(q): Query<WeatherQuery>,
) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({ "airports": [] }))).into_response();
    }
    let raw_icao = q
        .icao
        .unwrap_or_else(|| ctx.state.config.read().server.airport_icao.clone());
    let codes: Vec<String> = raw_icao
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| s.len() == 4 && s.chars().all(|c| c.is_ascii_alphanumeric()))
        .take(4)
        .collect();
    if codes.is_empty() {
        return Json(serde_json::json!({ "airports": [] })).into_response();
    }
    let ids = codes.join(",");
    if let Some((ts, cached)) = ctx.weather_cache.read().get(&ids) {
        if ts.elapsed() < std::time::Duration::from_secs(600) {
            return Json(serde_json::json!({ "airports": cached })).into_response();
        }
    }
    let url = format!("https://aviationweather.gov/api/data/metar?ids={ids}&format=json");
    let airports = match ctx.route_http.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => resp
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    {
        let mut wc = ctx.weather_cache.write();
        if wc.len() >= 64 {
            wc.clear();
        }
        wc.insert(ids, (std::time::Instant::now(), airports.clone()));
    }
    Json(serde_json::json!({ "airports": airports })).into_response()
}

#[derive(Deserialize)]
struct TranscriptAnnotateReq {
    bookmarked: Option<bool>,
    verified_text: Option<String>,
    /// Optional flight callsign(s) update: empty string clears `flight` to NULL;
    /// comma/space-separated values are normalized to uppercase ICAO codes.
    flight: Option<String>,
}

async fn api_update_transcript(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<TranscriptAnnotateReq>,
) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required to modify transcripts").into_response();
    }
    if let Some(ref vt) = body.verified_text {
        if vt.trim().is_empty() {
            return (StatusCode::BAD_REQUEST, "verified_text cannot be empty").into_response();
        }
        if vt.len() > 2000 {
            return (StatusCode::BAD_REQUEST, "verified_text too long").into_response();
        }
    }
    let norm_flight_owned: Option<Option<String>> = body.flight.as_ref().map(|raw| {
        let mut codes: Vec<String> = Vec::new();
        for part in raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
            let s = part.trim().to_ascii_uppercase();
            if !s.is_empty() && s.len() <= 16 && !codes.contains(&s) {
                codes.push(s);
            }
        }
        if codes.is_empty() {
            None
        } else {
            Some(codes.join(","))
        }
    });
    let norm_flight_arg: Option<Option<&str>> = norm_flight_owned
        .as_ref()
        .map(|opt| opt.as_deref());
    match ctx.state.db.update_transcript_annotation(
        &id,
        body.bookmarked,
        body.verified_text.as_deref(),
        norm_flight_arg,
    ) {
        Ok(updated) => {
            if updated {
                let mut trs = ctx.state.transcripts.write();
                if let Some(item) = trs.iter_mut().find(|t| t.id == id) {
                    if let Some(ref vt) = body.verified_text {
                        item.text = vt.trim().to_string();
                    }
                    if let Some(ref flt_opt) = norm_flight_owned {
                        item.flight = flt_opt.clone();
                    }
                }
            }
            Json(serde_json::json!({
                "ok": true,
                "updated": updated,
                "flight": norm_flight_owned.flatten(),
                "text": body.verified_text.as_deref().map(str::trim),
            }))
            .into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

async fn api_admin_export_dataset(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    let jsonl = ctx.state.db.export_dataset_jsonl(&ctx.rec_dir, 50_000);
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8"),
            (header::CONTENT_DISPOSITION, "attachment; filename=\"openairwave_dataset.jsonl\""),
        ],
        jsonl,
    )
        .into_response()
}

async fn api_metrics(State(ctx): State<AppCtx>) -> impl IntoResponse {
    let used_bytes = *ctx.state.disk_used_bytes.read();
    let file_count = *ctx.state.disk_file_count.read();
    let listeners = ctx.state.listeners.read().len();
    let adsb_count = ctx.state.adsb_aircraft.read().len();
    let discovered = ctx.state.discovered.read().len();
    let body = format!(
        "# TYPE openairwave_disk_used_bytes gauge\nopenairwave_disk_used_bytes {used_bytes}\n\
         # TYPE openairwave_recordings_files gauge\nopenairwave_recordings_files {file_count}\n\
         # TYPE openairwave_dynamic_listeners gauge\nopenairwave_dynamic_listeners {listeners}\n\
         # TYPE openairwave_adsb_aircraft gauge\nopenairwave_adsb_aircraft {adsb_count}\n\
         # TYPE openairwave_discovered_signals gauge\nopenairwave_discovered_signals {discovered}\n"
    );
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body)
}

async fn api_flight_route(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Path(callsign): Path<String>,
) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(Option::<FlightRouteInfo>::None)).into_response();
    }
    let (provider, api_key, custom_url, station_lat, station_lon) = {
        let cfg = ctx.state.config.read();
        (
            cfg.adsb.effective_route_provider(),
            cfg.adsb.route_api_key.clone(),
            cfg.adsb.route_custom_url.clone(),
            cfg.adsb.station_lat,
            cfg.adsb.station_lon,
        )
    };
    if provider == "off" {
        return Json(Option::<FlightRouteInfo>::None).into_response();
    }
    let code = callsign.trim().to_ascii_uppercase();
    if code.len() < 3 || code.len() > 12 || !code.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Json(Option::<FlightRouteInfo>::None).into_response();
    }
    if let Some(cached) = ctx.route_cache.read().get(&code).cloned() {
        return Json(cached).into_response();
    }

    let parse_dash_route = |route_str: &str, code: &str| -> Option<FlightRouteInfo> {
        let parts: Vec<&str> = route_str.split('-').map(str::trim).filter(|s| !s.is_empty()).collect();
        if parts.len() < 2 {
            return None;
        }
        Some(FlightRouteInfo {
            callsign: code.to_string(),
            iata: None,
            airline: None,
            origin_iata: Some(parts[0].to_string()),
            origin_city: None,
            dest_iata: Some(parts[parts.len() - 1].to_string()),
            dest_city: None,
        })
    };

    let info: Option<FlightRouteInfo> = match provider.as_str() {
        "adsbdb" => {
            let url = format!("https://api.adsbdb.com/v0/callsign/{code}");
            match ctx.route_http.get(&url).send().await {
                Ok(resp) if resp.status().is_success() => resp.json::<serde_json::Value>().await.ok().and_then(|v| {
                    let fr = v.get("response")?.get("flightroute")?;
                    let origin = fr.get("origin");
                    let dest = fr.get("destination");
                    let origin_iata = origin.and_then(|o| o.get("iata_code")).and_then(|s| s.as_str()).map(|s| s.to_string());
                    let dest_iata = dest.and_then(|d| d.get("iata_code")).and_then(|s| s.as_str()).map(|s| s.to_string());
                    if origin_iata.is_none() && dest_iata.is_none() {
                        return None;
                    }
                    Some(FlightRouteInfo {
                        callsign: code.clone(),
                        iata: fr.get("callsign_iata").and_then(|s| s.as_str()).map(|s| s.to_string()),
                        airline: fr.get("airline").and_then(|a| a.get("name")).and_then(|s| s.as_str()).map(|s| s.to_string()),
                        origin_iata,
                        origin_city: origin.and_then(|o| o.get("municipality")).and_then(|s| s.as_str()).map(|s| s.to_string()),
                        dest_iata,
                        dest_city: dest.and_then(|d| d.get("municipality")).and_then(|s| s.as_str()).map(|s| s.to_string()),
                    })
                }),
                _ => None,
            }
        }
        "adsblol" => {
            let (lat, lon) = {
                let map = ctx.state.adsb_aircraft.read();
                map.get(&code)
                    .and_then(|a| a.lat.zip(a.lon))
                    .or_else(|| station_lat.zip(station_lon))
                    .unwrap_or((0.0, 0.0))
            };
            let payload = serde_json::json!({
                "planes": [{ "callsign": code, "lat": lat, "lng": lon }]
            });
            match ctx
                .route_http
                .post("https://api.adsb.lol/api/0/routeset")
                .header(header::ACCEPT, "application/json")
                .json(&payload)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => resp.json::<serde_json::Value>().await.ok().and_then(|v| {
                    let first = v.as_array()?.first()?;
                    if let Some(airports) = first.get("_airports").and_then(|a| a.as_array()) {
                        if airports.len() >= 2 {
                            let o = airports.first()?;
                            let d = airports.last()?;
                            let oi = o.get("iata").or_else(|| o.get("icao")).and_then(|s| s.as_str()).map(|s| s.to_string());
                            let di = d.get("iata").or_else(|| d.get("icao")).and_then(|s| s.as_str()).map(|s| s.to_string());
                            if oi.is_some() || di.is_some() {
                                return Some(FlightRouteInfo {
                                    callsign: code.clone(),
                                    iata: None,
                                    airline: None,
                                    origin_iata: oi,
                                    origin_city: o.get("location").and_then(|s| s.as_str()).map(|s| s.to_string()),
                                    dest_iata: di,
                                    dest_city: d.get("location").and_then(|s| s.as_str()).map(|s| s.to_string()),
                                });
                            }
                        }
                    }
                    first
                        .get("_airport_codes_iata")
                        .or_else(|| first.get("airport_codes"))
                        .and_then(|s| s.as_str())
                        .and_then(|r| parse_dash_route(r, &code))
                }),
                _ => None,
            }
        }
        "hexdb" => {
            let url = format!("https://hexdb.io/api/v1/route/iata/{code}");
            match ctx.route_http.get(&url).send().await {
                Ok(resp) if resp.status().is_success() => resp
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("route")?.as_str().and_then(|r| parse_dash_route(r, &code))),
                _ => None,
            }
        }
        "flightaware" => {
            let Some(key) = api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                return Json(Option::<FlightRouteInfo>::None).into_response();
            };
            let url = format!("https://aeroapi.flightaware.com/aeroapi/flights/{code}?max_pages=1");
            match ctx.route_http.get(&url).header("x-apikey", key).send().await {
                Ok(resp) if resp.status().is_success() => resp.json::<serde_json::Value>().await.ok().and_then(|v| {
                    let f = v.get("flights")?.as_array()?.first()?;
                    let o = f.get("origin");
                    let d = f.get("destination");
                    let oi = o.and_then(|x| x.get("code_iata").or_else(|| x.get("code_icao"))).and_then(|s| s.as_str()).map(|s| s.to_string());
                    let di = d.and_then(|x| x.get("code_iata").or_else(|| x.get("code_icao"))).and_then(|s| s.as_str()).map(|s| s.to_string());
                    if oi.is_none() && di.is_none() {
                        return None;
                    }
                    Some(FlightRouteInfo {
                        callsign: code.clone(),
                        iata: f.get("ident_iata").and_then(|s| s.as_str()).map(|s| s.to_string()),
                        airline: f.get("operator").and_then(|s| s.as_str()).map(|s| s.to_string()),
                        origin_iata: oi,
                        origin_city: o.and_then(|x| x.get("city")).and_then(|s| s.as_str()).map(|s| s.to_string()),
                        dest_iata: di,
                        dest_city: d.and_then(|x| x.get("city")).and_then(|s| s.as_str()).map(|s| s.to_string()),
                    })
                }),
                _ => None,
            }
        }
        "custom" => {
            let Some(tmpl) = custom_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                return Json(Option::<FlightRouteInfo>::None).into_response();
            };
            if !(tmpl.starts_with("http://") || tmpl.starts_with("https://")) {
                return Json(Option::<FlightRouteInfo>::None).into_response();
            }
            let url = tmpl.replace("{callsign}", &code);
            let mut req = ctx.route_http.get(&url);
            if let Some(key) = api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                req = req.bearer_auth(key);
            }
            match req.send().await {
                Ok(resp) if resp.status().is_success() => resp.json::<serde_json::Value>().await.ok().and_then(|v| {
                    if let Some(r) = v.get("route").and_then(|s| s.as_str()) {
                        return parse_dash_route(r, &code);
                    }
                    let oi = v.get("origin_iata").or_else(|| v.get("origin")).and_then(|s| s.as_str()).map(|s| s.to_string());
                    let di = v.get("dest_iata").or_else(|| v.get("destination")).and_then(|s| s.as_str()).map(|s| s.to_string());
                    if oi.is_none() && di.is_none() {
                        return None;
                    }
                    Some(FlightRouteInfo {
                        callsign: code.clone(),
                        iata: v.get("iata").and_then(|s| s.as_str()).map(|s| s.to_string()),
                        airline: v.get("airline").and_then(|s| s.as_str()).map(|s| s.to_string()),
                        origin_iata: oi,
                        origin_city: v.get("origin_city").and_then(|s| s.as_str()).map(|s| s.to_string()),
                        dest_iata: di,
                        dest_city: v.get("dest_city").and_then(|s| s.as_str()).map(|s| s.to_string()),
                    })
                }),
                _ => None,
            }
        }
        _ => None,
    };
    {
        let mut cache = ctx.route_cache.write();
        if cache.len() >= 2000 {
            cache.clear();
        }
        cache.insert(code, info.clone());
    }
    Json(info).into_response()
}

async fn api_vdl2_stats(State(ctx): State<AppCtx>, headers: HeaderMap) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(openairwave_core::Vdl2LinkStats::default()),
        )
            .into_response();
    }
    let snap = ctx
        .state
        .vdl2_stats
        .lock()
        .map(|s| s.snapshot())
        .unwrap_or_default();
    Json(snap).into_response()
}

async fn api_discovered(State(ctx): State<AppCtx>, headers: HeaderMap) -> impl IntoResponse {
    if !ctx.can_listen(&headers) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!([]))).into_response();
    }
    let list: Vec<_> = ctx.state.discovered.read().values().cloned().collect();
    Json(list).into_response()
}

async fn api_streams(State(ctx): State<AppCtx>) -> impl IntoResponse {
    // Redact both RTMP stream keys and internal TCP bind addresses in public status endpoint
    let list: Vec<_> = ctx
        .state
        .list_stream_statuses()
        .into_iter()
        .map(|mut s| {
            if s.rtmp_url.is_some() {
                s.rtmp_url = Some("rtmp://***".to_string());
            }
            if s.tcp_bind.is_some() {
                s.tcp_bind = Some("tcp://***".to_string());
            }
            s
        })
        .collect();
    Json(list)
}

async fn api_stt_config(State(ctx): State<AppCtx>, headers: HeaderMap) -> impl IntoResponse {
    let cfg = ctx.state.stt_client.config();
    if ctx.is_admin(&headers) {
        Json(serde_json::json!({
            "enabled": cfg.enabled,
            "endpoint": cfg.endpoint,
            "model": cfg.model,
            "language": cfg.language,
        }))
    } else {
        Json(serde_json::json!({
            "enabled": cfg.enabled,
            "model": cfg.model,
            "language": cfg.language,
        }))
    }
}

// ===== Admin-only Full Configuration Console APIs =====

async fn api_admin_config(State(ctx): State<AppCtx>, headers: HeaderMap) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    let mut val = serde_json::to_value(ctx.state.config.read().clone()).unwrap_or_default();
    if let Some(obj) = val.as_object_mut() {
        obj.insert(
            "default_llm_system_prompt".to_string(),
            serde_json::Value::String(openairwave_stt::DEFAULT_ATC_SYSTEM_PROMPT.to_string()),
        );
    }
    Json(val).into_response()
}

#[derive(Deserialize)]
struct ServerDspUpdate {
    server: ServerConfig,
    dsp: DspConfig,
}

async fn api_admin_update_server_dsp(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Json(mut req): Json<ServerDspUpdate>,
) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    if req.dsp.audio_sample_rate < 8000 {
        return (StatusCode::BAD_REQUEST, "Invalid audio sample rate").into_response();
    }
    let norm_codec = req.server.auto_compress_codec.trim().to_ascii_lowercase();
    if !matches!(norm_codec.as_str(), "opus" | "aac" | "flac") {
        return (StatusCode::BAD_REQUEST, "auto_compress_codec must be opus, aac, or flac").into_response();
    }
    req.server.auto_compress_codec = norm_codec;
    req.server.auto_compress_start_hour = req.server.auto_compress_start_hour.min(23);
    req.server.auto_compress_end_hour = req.server.auto_compress_end_hour.min(23);
    // Allow saving general server/DSP settings when running with an env or temporary admin password
    let has_fallback_pw = ctx.ephemeral_admin_pw.is_some();
    if req.server.admin_password.trim().is_empty() && !has_fallback_pw {
        return (StatusCode::BAD_REQUEST, "Admin password cannot be empty without OPENAIRWAVE_ADMIN_PASSWORD").into_response();
    }
    let pw_changed = {
        let mut cfg = ctx.state.config.write();
        let changed = cfg.server.admin_password != req.server.admin_password
            || cfg.server.listener_password != req.server.listener_password;
        cfg.server = req.server;
        cfg.dsp = req.dsp;
        changed
    };
    if pw_changed {
        let cur_tok = extract_token(&headers);
        ctx.sessions
            .write()
            .retain(|k, _| cur_tok.as_deref() == Some(k.as_str()));
        let _ = ctx.revoke_tx.send("*".to_string());
    }
    if let Err(e) = ctx.save_config() {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("Save failed: {e}")).into_response();
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn api_admin_update_stt(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Json(mut new_stt): Json<SttConfig>,
) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    let ep = new_stt.endpoint.trim();
    if new_stt.enabled && !(ep.starts_with("http://") || ep.starts_with("https://")) {
        return (StatusCode::BAD_REQUEST, "Endpoint must start with http:// or https://").into_response();
    }
    new_stt.timeout_secs = new_stt.timeout_secs.clamp(4, 120);
    ctx.state.stt_client.update_config(new_stt.clone());
    ctx.state.config.write().stt = new_stt.clone();
    if let Err(e) = ctx.save_config() {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("Save failed: {e}")).into_response();
    }
    Json(serde_json::json!({ "ok": true, "stt": new_stt })).into_response()
}

async fn api_admin_update_llm(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Json(mut new_llm): Json<openairwave_core::LlmConfig>,
) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    let ep = new_llm.endpoint.trim();
    if new_llm.enabled && !(ep.starts_with("http://") || ep.starts_with("https://")) {
        return (StatusCode::BAD_REQUEST, "Endpoint must start with http:// or https://").into_response();
    }
    new_llm.timeout_secs = new_llm.timeout_secs.clamp(4, 120);
    // Normalize empty or identical-to-default system_prompt to None so built-in upgrades apply cleanly
    new_llm.system_prompt = new_llm
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != openairwave_stt::DEFAULT_ATC_SYSTEM_PROMPT.trim())
        .map(str::to_string);
    ctx.state.llm_client.update_config(new_llm.clone());
    ctx.state.config.write().llm = new_llm.clone();
    if let Err(e) = ctx.save_config() {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("Save failed: {e}")).into_response();
    }
    Json(serde_json::json!({ "ok": true, "llm": new_llm })).into_response()
}

async fn api_admin_update_adsb(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Json(mut new_adsb): Json<openairwave_core::AdsbConfig>,
) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    let urls = new_adsb.parsed_urls();
    if new_adsb.enabled {
        if urls.is_empty()
            || !urls
                .iter()
                .all(|u| u.starts_with("http://") || u.starts_with("https://"))
        {
            return (
                StatusCode::BAD_REQUEST,
                "Each aircraft_json_url entry must start with http:// or https://",
            )
                .into_response();
        }
    }
    if !urls.is_empty() {
        new_adsb.aircraft_json_url = urls.join(", ");
    }
    if let Some(lat) = new_adsb.station_lat {
        if !(-90.0..=90.0).contains(&lat) {
            return (StatusCode::BAD_REQUEST, "station_lat must be in [-90, 90]").into_response();
        }
    }
    if let Some(lon) = new_adsb.station_lon {
        if !(-180.0..=180.0).contains(&lon) {
            return (StatusCode::BAD_REQUEST, "station_lon must be in [-180, 180]").into_response();
        }
    }
    new_adsb.poll_secs = new_adsb.poll_secs.clamp(1, 300);
    let prov = new_adsb.effective_route_provider();
    new_adsb.route_provider = prov.clone();
    new_adsb.route_lookup_enabled = prov != "off";
    if prov == "custom" {
        let cu = new_adsb.route_custom_url.as_deref().map(str::trim).unwrap_or("");
        if !(cu.starts_with("http://") || cu.starts_with("https://")) || !cu.contains("{callsign}") {
            return (
                StatusCode::BAD_REQUEST,
                "Custom route URL must start with http:// or https:// and contain {callsign}",
            )
                .into_response();
        }
    }
    if !new_adsb.enabled {
        ctx.state.adsb_aircraft.write().clear();
        *ctx.state.adsb_updated_at.write() = None;
    }
    ctx.route_cache.write().clear();
    ctx.state.config.write().adsb = new_adsb.clone();
    if let Err(e) = ctx.save_config() {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("Save failed: {e}")).into_response();
    }
    Json(serde_json::json!({ "ok": true, "adsb": new_adsb })).into_response()
}

async fn api_admin_upsert_device(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Json(mut dev): Json<DeviceConfig>,
) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    if dev.id.is_empty() || dev.sample_rate_hz < 100_000 {
        return (StatusCode::BAD_REQUEST, "Invalid device id or sample rate").into_response();
    }
    dev.diversity_delay_ms = if dev.diversity_delay_ms.is_finite() {
        dev.diversity_delay_ms.clamp(-500.0, 500.0)
    } else {
        0.0
    };
    dev.diversity_parent_id = dev
        .diversity_parent_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if dev.diversity_parent_id.as_deref() == Some(dev.id.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            "A device cannot be a diversity companion to itself",
        )
            .into_response();
    }
    let _save_guard = ctx.config_save_lock.lock();
    let prev_devices = {
        let mut cfg = ctx.state.config.write();
        if let Some(ref pid) = dev.diversity_parent_id {
            let Some(parent) = cfg.devices.iter().find(|d| &d.id == pid) else {
                return (
                    StatusCode::BAD_REQUEST,
                    "Diversity primary device does not exist",
                )
                    .into_response();
            };
            if parent.diversity_parent().is_some() {
                return (
                    StatusCode::BAD_REQUEST,
                    "Target primary device is itself a diversity companion (chains are not allowed)",
                )
                    .into_response();
            }
            if cfg
                .devices
                .iter()
                .any(|d| d.id != dev.id && d.diversity_parent() == Some(dev.id.as_str()))
            {
                return (
                    StatusCode::BAD_REQUEST,
                    "This device already has diversity companions pointing to it",
                )
                    .into_response();
            }
        }
        let prev = cfg.devices.clone();
        if let Some(pos) = cfg.devices.iter().position(|d| d.id == dev.id) {
            cfg.devices[pos] = dev.clone();
        } else {
            cfg.devices.push(dev.clone());
        }
        prev
    };
    if let Err(e) = ctx.save_config() {
        ctx.state.config.write().devices = prev_devices;
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("Save failed: {e}")).into_response();
    }
    Json(serde_json::json!({ "ok": true, "device": dev })).into_response()
}

async fn api_admin_delete_device(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    let _save_guard = ctx.config_save_lock.lock();
    let prev_devices = {
        let mut cfg = ctx.state.config.write();
        let prev = cfg.devices.clone();
        cfg.devices.retain(|d| d.id != id);
        for d in &mut cfg.devices {
            if d.diversity_parent() == Some(id.as_str()) {
                d.diversity_parent_id = None;
            }
        }
        prev
    };
    if let Err(e) = ctx.save_config() {
        ctx.state.config.write().devices = prev_devices;
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("Save failed: {e}")).into_response();
    }
    Json(serde_json::json!({ "ok": true, "deleted": id })).into_response()
}

async fn api_admin_upsert_channel(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Json(ch): Json<PinnedChannelConfig>,
) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    if ch.id.is_empty()
        || !ch
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return (StatusCode::BAD_REQUEST, "Channel id must be alphanumeric/-/_").into_response();
    }
    let _save_guard = ctx.config_save_lock.lock();
    let (prev_channels, tuning_changed) = {
        let mut cfg = ctx.state.config.write();
        let prev = cfg.channels.clone();
        let mut changed = false;
        if let Some(pos) = cfg.channels.iter().position(|c| c.id == ch.id) {
            let old = &cfg.channels[pos];
            changed = old.device_id != ch.device_id
                || old.freq_hz != ch.freq_hz
                || old.mode != ch.mode;
            cfg.channels[pos] = ch.clone();
            // Deduplicate any stale duplicate IDs from hand-edited TOML
            let mut idx = 0usize;
            cfg.channels.retain(|c| {
                let keep = idx == pos || c.id != ch.id;
                idx += 1;
                keep
            });
        } else {
            cfg.channels.push(ch.clone());
        }
        (prev, changed)
    };
    if let Err(e) = ctx.save_config() {
        ctx.state.config.write().channels = prev_channels;
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("Save failed: {e}")).into_response();
    }
    if tuning_changed {
        ctx.state.diversity_audio.write().remove(&ch.id);
        ctx.state.pinned_audio.write().remove(&ch.id);
    }
    Json(serde_json::json!({ "ok": true, "channel": ch })).into_response()
}

#[derive(Deserialize)]
struct ReorderChannelsReq {
    ids: Vec<String>,
}

async fn api_admin_reorder_channels(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Json(req): Json<ReorderChannelsReq>,
) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    let _save_guard = ctx.config_save_lock.lock();
    let prev_channels = {
        let mut cfg = ctx.state.config.write();
        let prev = cfg.channels.clone();
        let mut by_id: HashMap<String, PinnedChannelConfig> =
            cfg.channels.drain(..).map(|c| (c.id.clone(), c)).collect();
        let mut ordered: Vec<PinnedChannelConfig> = Vec::with_capacity(prev.len());
        for id in &req.ids {
            if let Some(ch) = by_id.remove(id) {
                ordered.push(ch);
            }
        }
        for c in &prev {
            if let Some(ch) = by_id.remove(&c.id) {
                ordered.push(ch);
            }
        }
        cfg.channels = ordered;
        prev
    };
    if let Err(e) = ctx.save_config() {
        ctx.state.config.write().channels = prev_channels;
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("Save failed: {e}")).into_response();
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn api_admin_delete_channel(
    State(ctx): State<AppCtx>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    ctx.state.config.write().channels.retain(|c| c.id != id);
    ctx.state.diversity_audio.write().remove(&id);
    ctx.state.pinned_audio.write().remove(&id);
    let _ = ctx.save_config();
    Json(serde_json::json!({ "ok": true, "deleted": id })).into_response()
}

async fn api_admin_probe_sdr(State(ctx): State<AppCtx>, headers: HeaderMap) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    let out = tokio::process::Command::new("SoapySDRUtil")
        .arg("--find")
        .output()
        .await;
    let text = match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
        Err(e) => format!("SoapySDRUtil error: {e}"),
    };
    Json(serde_json::json!({ "output": text })).into_response()
}

async fn api_admin_export_toml(State(ctx): State<AppCtx>, headers: HeaderMap) -> impl IntoResponse {
    if !ctx.is_admin(&headers) {
        return (StatusCode::UNAUTHORIZED, "Admin login required").into_response();
    }
    let cfg = ctx.state.config.read().clone();
    match toml::to_string_pretty(&cfg) {
        Ok(s) => (
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            s,
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

// ===== WebSockets (with Pinned Shared Audio Fan-Out + Dynamic VFO Quota + Login Gate) =====

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientRadioCmd {
    Tune {
        device_id: String,
        freq_hz: i64,
        mode: DemodMode,
        bandwidth_hz: Option<u32>,
        squelch_db: Option<f32>,
        time_offset_secs: Option<f32>,
        #[serde(default)]
        wf_source: Option<String>,
        #[serde(default)]
        audio_source: Option<String>,
    },
    SetTimeOffset {
        time_offset_secs: f32,
    },
    SetSquelch {
        squelch_db: f32,
    },
    SetWaterfall {
        wf_source: String,
    },
    SetAudioSource {
        audio_source: String,
    },
}

fn median_u8(bins: &[u8]) -> u8 {
    if bins.is_empty() {
        return 0;
    }
    let mut hist = [0u32; 256];
    for &b in bins {
        hist[b as usize] += 1;
    }
    let target = (bins.len() as u32) / 2;
    let mut acc = 0u32;
    for (val, &cnt) in hist.iter().enumerate() {
        acc += cnt;
        if acc > target {
            return val as u8;
        }
    }
    255
}

/// Fuse one or more Diversity Companion waterfall frames onto the Primary SDR's frequency grid.
///
/// Aligns each companion's median noise floor to the primary's median noise floor, applies a
/// soft SNR knee so uncorrelated thermal noise never creates a visible brightness step across
/// the companion's passband, and masks each companion's zero-IF DC spike (`±2.5` FFT bins).
fn fuse_waterfall_bins(
    primary: &crate::engine::WaterfallPacket,
    companions: &[crate::engine::WaterfallPacket],
) -> Vec<u8> {
    let n_p = primary.bins_u8.len();
    let sr_p = primary.sample_rate_hz as f64;
    if n_p == 0 || sr_p <= 0.0 || companions.is_empty() {
        return primary.bins_u8.clone();
    }

    let floor_p = median_u8(&primary.bins_u8) as i32;
    let p_start = primary.center_freq_hz as f64 - sr_p * 0.5;
    let p_bin_hz = sr_p / (n_p as f64);
    let mut out = primary.bins_u8.clone();

    for comp in companions {
        let n_c = comp.bins_u8.len();
        let sr_c = comp.sample_rate_hz as f64;
        if n_c < 16 || sr_c <= 0.0 {
            continue;
        }
        let floor_c = median_u8(&comp.bins_u8) as i32;
        let c_start = comp.center_freq_hz as f64 - sr_c * 0.5;
        let c_bin_hz = sr_c / (n_c as f64);
        let edge_margin = (n_c as f64) * 0.02;
        let dc_center = (n_c as f64) * 0.5 - 0.5;

        for (i, out_val) in out.iter_mut().enumerate() {
            let f_hz = p_start + (i as f64 + 0.5) * p_bin_hz;
            let pos = ((f_hz - c_start) / c_bin_hz) - 0.5;
            if pos < edge_margin || pos > (n_c as f64 - 1.0 - edge_margin) {
                continue;
            }
            if (pos - dc_center).abs() <= 2.5 {
                continue;
            }

            let c_val = if p_bin_hz > c_bin_hz {
                let lo = (((f_hz - 0.5 * p_bin_hz - c_start) / c_bin_hz).floor() as isize)
                    .clamp(0, n_c as isize - 1) as usize;
                let hi = (((f_hz + 0.5 * p_bin_hz - c_start) / c_bin_hz).floor() as isize)
                    .clamp(0, n_c as isize - 1) as usize;
                let mut m = floor_c;
                for k in lo..=hi {
                    if (k as f64 - dc_center).abs() > 2.5 {
                        m = m.max(comp.bins_u8[k] as i32);
                    }
                }
                m
            } else {
                let idx0 = (pos.floor() as isize).clamp(0, n_c as isize - 2) as usize;
                let frac = (pos - idx0 as f64).clamp(0.0, 1.0);
                let v0 = comp.bins_u8[idx0] as f64;
                let v1 = comp.bins_u8[idx0 + 1] as f64;
                (v0 + (v1 - v0) * frac).round() as i32
            };

            let c_snr = c_val - floor_c;
            if c_snr <= 4 {
                continue;
            }
            let eff_snr = if c_snr < 10 {
                (c_snr * (c_snr - 4) + 3) / 6
            } else {
                c_snr
            };
            let mapped = (floor_p + eff_snr).clamp(0, 255) as u8;
            if mapped > *out_val {
                *out_val = mapped;
            }
        }
    }

    out
}

async fn ws_radio_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(ctx): State<AppCtx>,
) -> impl IntoResponse {
    let tok = extract_token(&headers);
    ws.on_upgrade(move |socket| handle_radio_ws(socket, ctx, tok))
}

async fn handle_radio_ws(socket: WebSocket, ctx: AppCtx, session_token: Option<String>) {
    let state = Arc::clone(&ctx.state);
    let (mut ws_tx, mut ws_rx) = socket.split();
    let listener_id = Uuid::new_v4().to_string();

    let (default_dev_id, default_freq) = {
        let devs = state.devices.read();
        if let Some(d) = devs
            .values()
            .find(|d| d.config.diversity_parent().is_none())
            .or_else(|| devs.values().next())
        {
            (d.config.id.clone(), d.config.center_freq_hz)
        } else {
            ("none".to_string(), 118_100_000)
        }
    };

    let mut cur_device = default_dev_id;
    let mut cur_wf_source = "merged".to_string();
    let mut cur_audio_source = "auto".to_string();
    let mut companion_wf_cache: HashMap<String, (crate::engine::WaterfallPacket, std::time::Instant)> =
        HashMap::new();
    let mut last_primary_wf: Option<std::time::Instant> = None;
    let mut primary_wait_since = std::time::Instant::now();
    let mut cur_freq = default_freq;
    let mut cur_mode = DemodMode::Am;
    let mut cur_bandwidth = DemodMode::Am.default_bandwidth_hz();
    let mut cur_squelch = -60.0f32;
    let mut cur_time_offset = 0.0f32;

    let mut wf_rx = state.wf_tx.subscribe();
    let mut revoke_rx = ctx.revoke_tx.subscribe();
    let mut meter_tick = tokio::time::interval(std::time::Duration::from_millis(160));
    let mut audio_rx: Option<broadcast::Receiver<Vec<f32>>> = None;
    let mut active_metric_key: Option<String> = None;
    let mut using_dynamic_slot = false;
    let audio_sr = state.config.read().dsp.audio_sample_rate;
    // Batch micro-chunks (1.36 ms @ 24 MSPS) into smooth 40 ms WebSocket frames (25 fps instead of 732 fps!)
    let audio_batch_target = ((audio_sr as usize) * 40 / 1000).max(480);
    let mut pcm_batch: Vec<i16> = Vec::with_capacity(audio_batch_target + 256);

    // Helper closure to bind audio_rx to either a shared pinned channel (unlimited!) or a dynamic VFO slot (capped!)
    let attach_audio = |dev_id: &str,
                            audio_src: &str,
                            freq_hz: i64,
                            mode: DemodMode,
                            bw_hz: u32,
                            sq: f32,
                            to: f32,
                            using_dyn: &mut bool,
                            metric_key: &mut Option<String>|
     -> (Option<broadcast::Receiver<Vec<f32>>>, Option<String>) {
        if !ctx.can_listen_token(session_token.as_deref()) {
            state.listeners.write().remove(&listener_id);
            *using_dyn = false;
            *metric_key = None;
            return (None, Some("Login required to listen to audio".to_string()));
        }

        // 1. Check if this matches a pinned channel (live, time_offset < 0.2s, default bandwidth) -> ZERO extra DSP!
        //    If the user customized bandwidth_hz (e.g. 6k/8k/12k/15k vs pinned default), allocate a dynamic VFO
        //    so the live GPU DDC passband & AM audio LPF immediately reflect their requested bandwidth.
        if to < 0.2 {
            // Also match primary channels shadowed onto a user-configured Diversity Companion SDR
            let companion_parent_id = state.devices.read().get(dev_id).and_then(|rt| {
                if rt.config.covers_rf_freq_hz(freq_hz, bw_hz) {
                    rt.config.diversity_parent().map(str::to_string)
                } else {
                    None
                }
            });
            let matched = {
                let cfg = state.config.read();
                cfg.channels
                    .iter()
                    .find(|c| {
                        let dev_ok = c.device_id == dev_id
                            || (companion_parent_id.as_deref() == Some(c.device_id.as_str())
                                && !c.mode.is_digital());
                        dev_ok
                            && (c.freq_hz - freq_hz).abs() <= 1_500
                            && (c.mode == mode || (c.mode.is_digital() && mode == DemodMode::Am))
                            && c.effective_bandwidth_hz().abs_diff(bw_hz) <= 500
                    })
                    .map(|c| (c.id.clone(), c.device_id.clone()))
            };
            if let Some((cid, ch_primary_dev)) = matched {
                let want_auto = audio_src.is_empty() || audio_src == "auto";
                // Explicit companion selection: subscribe directly to its zero-extra-DSP shadow stream!
                if !want_auto && audio_src != ch_primary_dev {
                    let shadow_key = format!("__divshadow:{}:{}", audio_src, cid);
                    if let Some(tx) = state.pinned_audio.read().get(&shadow_key) {
                        if *using_dyn {
                            state.listeners.write().remove(&listener_id);
                            state.channel_metrics.write().remove(&listener_id);
                            *using_dyn = false;
                        }
                        *metric_key = Some(shadow_key);
                        return (Some(tx.subscribe()), None);
                    }
                }
                // Auto diversity mode: prefer Voting Diversity Hub when active
                if want_auto {
                    if let Some((div_metric_key, div_tx)) =
                        state.diversity_audio.read().get(&cid).cloned()
                    {
                        if *using_dyn {
                            state.listeners.write().remove(&listener_id);
                            state.channel_metrics.write().remove(&listener_id);
                            *using_dyn = false;
                        }
                        *metric_key = Some(div_metric_key);
                        return (Some(div_tx.subscribe()), None);
                    }
                }
                // Explicit primary selection (or fallback when requested companion doesn't cover freq)
                if let Some(tx) = state.pinned_audio.read().get(&cid) {
                    if *using_dyn {
                        state.listeners.write().remove(&listener_id);
                        state.channel_metrics.write().remove(&listener_id);
                        *using_dyn = false;
                    }
                    *metric_key = Some(cid);
                    return (Some(tx.subscribe()), None);
                }
            }
        }

        // 2. Otherwise acquire or update a dynamic VFO slot subject to `max_dynamic_listeners`
        //    Honor explicit `audio_src` if that SDR covers `(freq_hz, bw_hz)`; otherwise prefer primary
        //    and fall back to a covering companion on asymmetric band extensions.
        let vfo_dev_id = {
            let devs = state.devices.read();
            let explicit_ok = !audio_src.is_empty()
                && audio_src != "auto"
                && devs
                    .get(audio_src)
                    .map(|rt| {
                        (audio_src == dev_id || rt.config.diversity_parent() == Some(dev_id))
                            && rt.config.covers_rf_freq_hz(freq_hz, bw_hz)
                    })
                    .unwrap_or(false);
            if explicit_ok {
                audio_src.to_string()
            } else {
                let primary_covers = devs
                    .get(dev_id)
                    .map(|rt| rt.config.covers_rf_freq_hz(freq_hz, bw_hz))
                    .unwrap_or(true);
                if primary_covers {
                    dev_id.to_string()
                } else {
                    devs.values()
                        .find(|rt| {
                            rt.config.diversity_parent() == Some(dev_id)
                                && rt.config.covers_rf_freq_hz(freq_hz, bw_hz)
                        })
                        .map(|rt| rt.config.id.clone())
                        .unwrap_or_else(|| dev_id.to_string())
                }
            }
        };
        let max_dyn = state.config.read().server.max_dynamic_listeners;
        let mut listeners = state.listeners.write();
        if let Some(existing) = listeners.get(&listener_id) {
            let mut l = existing.write();
            l.device_id = vfo_dev_id;
            l.rf_freq_hz = freq_hz;
            l.mode = mode;
            l.bandwidth_hz = bw_hz;
            l.squelch_db = sq;
            l.time_offset_secs = to;
            *metric_key = Some(listener_id.clone());
            return (Some(l.audio_tx.subscribe()), None);
        }
        if listeners.len() >= max_dyn {
            *using_dyn = false;
            *metric_key = None;
            return (
                None,
                Some(format!(
                    "Free-tuning VFO quota full ({}/{}). Please tune a pinned channel or try again later.",
                    listeners.len(),
                    max_dyn
                )),
            );
        }
        let (tx, rx) = broadcast::channel::<Vec<f32>>(512);
        listeners.insert(
            listener_id.clone(),
            Arc::new(RwLock::new(DynamicListener {
                id: listener_id.clone(),
                device_id: vfo_dev_id,
                rf_freq_hz: freq_hz,
                mode,
                bandwidth_hz: bw_hz,
                squelch_db: sq,
                time_offset_secs: to,
                audio_tx: tx,
            })),
        );
        *using_dyn = true;
        *metric_key = Some(listener_id.clone());
        (Some(rx), None)
    };

    loop {
        tokio::select! {
            _ = meter_tick.tick() => {
                if let Some(ref key) = active_metric_key {
                    let metric = state.channel_metrics.read().get(key).copied();
                    if let Some((signal_db, snr_db, squelch_open)) = metric {
                        let msg = serde_json::json!({
                            "type": "meter",
                            "signal_db": (signal_db * 10.0).round() / 10.0,
                            "snr_db": (snr_db * 10.0).round() / 10.0,
                            "squelch_open": squelch_open,
                            "shared_pinned": !using_dynamic_slot,
                        })
                        .to_string();
                        if ws_tx.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
            rev = revoke_rx.recv() => {
                let should_check = match rev {
                    Ok(rev_tok) => rev_tok == "*" || session_token.as_deref() == Some(rev_tok.as_str()),
                    Err(broadcast::error::RecvError::Lagged(_)) => true,
                    Err(broadcast::error::RecvError::Closed) => false,
                };
                if should_check && !ctx.can_listen_token(session_token.as_deref()) {
                    state.listeners.write().remove(&listener_id);
                    using_dynamic_slot = false;
                    audio_rx = None;
                }
            }
            cmd = ws_rx.next() => {
                match cmd {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(parsed) = serde_json::from_str::<ClientRadioCmd>(&txt) {
                            let mut rebind_audio = true;
                            match parsed {
                                ClientRadioCmd::Tune { device_id, freq_hz, mode, bandwidth_hz, squelch_db, time_offset_secs, wf_source, audio_source } => {
                                    if cur_device != device_id {
                                        companion_wf_cache.clear();
                                        last_primary_wf = None;
                                        primary_wait_since = std::time::Instant::now();
                                    }
                                    cur_device = device_id;
                                    cur_freq = freq_hz;
                                    cur_mode = mode;
                                    cur_bandwidth = bandwidth_hz.unwrap_or_else(|| mode.default_bandwidth_hz());
                                    if let Some(sq) = squelch_db { cur_squelch = sq; }
                                    if let Some(to) = time_offset_secs { cur_time_offset = to.max(0.0); }
                                    if let Some(src) = wf_source {
                                        if !src.trim().is_empty() {
                                            cur_wf_source = src;
                                        }
                                    }
                                    if let Some(asrc) = audio_source {
                                        if !asrc.trim().is_empty() {
                                            cur_audio_source = asrc;
                                        }
                                    }
                                }
                                ClientRadioCmd::SetTimeOffset { time_offset_secs } => {
                                    cur_time_offset = time_offset_secs.max(0.0);
                                }
                                ClientRadioCmd::SetSquelch { squelch_db } => {
                                    cur_squelch = squelch_db;
                                }
                                ClientRadioCmd::SetWaterfall { wf_source } => {
                                    if !wf_source.trim().is_empty() {
                                        cur_wf_source = wf_source;
                                    }
                                    rebind_audio = false;
                                }
                                ClientRadioCmd::SetAudioSource { audio_source } => {
                                    if !audio_source.trim().is_empty() {
                                        cur_audio_source = audio_source;
                                    }
                                    pcm_batch.clear();
                                }
                            }
                            if rebind_audio {
                                let (maybe_rx, maybe_notice) = attach_audio(
                                    &cur_device, &cur_audio_source, cur_freq, cur_mode, cur_bandwidth, cur_squelch, cur_time_offset, &mut using_dynamic_slot, &mut active_metric_key
                                );
                                audio_rx = maybe_rx;
                                if let Some(notice) = maybe_notice {
                                    let msg = serde_json::json!({ "type": "notice", "message": notice }).to_string();
                                    let _ = ws_tx.send(Message::Text(msg.into())).await;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
            wf = wf_rx.recv() => {
                if let Ok(pkt) = wf {
                    let is_companion_of_cur = if pkt.device_id != cur_device {
                        state
                            .devices
                            .read()
                            .get(&pkt.device_id)
                            .and_then(|rt| rt.config.diversity_parent())
                            == Some(cur_device.as_str())
                    } else {
                        false
                    };

                    if is_companion_of_cur {
                        companion_wf_cache
                            .insert(pkt.device_id.clone(), (pkt.clone(), std::time::Instant::now()));
                        let primary_stalled = last_primary_wf
                            .unwrap_or(primary_wait_since)
                            .elapsed()
                            > std::time::Duration::from_millis(650);
                        let is_failover_companion = primary_stalled
                            && (cur_wf_source == "merged" || cur_wf_source == cur_device)
                            && companion_wf_cache
                                .iter()
                                .filter(|(_, (_, ts))| {
                                    ts.elapsed() <= std::time::Duration::from_millis(650)
                                })
                                .map(|(cid, _)| cid.as_str())
                                .min()
                                == Some(pkt.device_id.as_str());
                        if cur_wf_source == pkt.device_id || is_failover_companion {
                            let mut frame = Vec::with_capacity(13 + pkt.bins_u8.len());
                            frame.push(0x01u8);
                            frame.extend_from_slice(&pkt.center_freq_hz.to_le_bytes());
                            frame.extend_from_slice(&pkt.sample_rate_hz.to_le_bytes());
                            frame.extend_from_slice(&pkt.bins_u8);
                            if ws_tx.send(Message::Binary(frame.into())).await.is_err() {
                                break;
                            }
                        }
                    } else if pkt.device_id == cur_device {
                        last_primary_wf = Some(std::time::Instant::now());
                        // Always prune stale/detached companion entries so a stalled companion
                        // immediately falls back to primary/merged waterfall instead of freezing.
                        companion_wf_cache.retain(|cid, (_, ts)| {
                            ts.elapsed() <= std::time::Duration::from_millis(650)
                                && state
                                    .devices
                                    .read()
                                    .get(cid)
                                    .and_then(|rt| rt.config.diversity_parent())
                                    == Some(cur_device.as_str())
                        });
                        let send_bins: Option<std::borrow::Cow<'_, [u8]>> =
                            if cur_wf_source == cur_device {
                                Some(std::borrow::Cow::Borrowed(&pkt.bins_u8))
                            } else if cur_wf_source == "merged"
                                || !companion_wf_cache.contains_key(&cur_wf_source)
                            {
                                if companion_wf_cache.is_empty() {
                                    Some(std::borrow::Cow::Borrowed(&pkt.bins_u8))
                                } else {
                                    let fresh: Vec<crate::engine::WaterfallPacket> =
                                        companion_wf_cache.values().map(|(p, _)| p.clone()).collect();
                                    Some(std::borrow::Cow::Owned(fuse_waterfall_bins(&pkt, &fresh)))
                                }
                            } else {
                                // Explicitly viewing a live companion SDR's own waterfall
                                None
                            };

                        if let Some(bins) = send_bins {
                            let mut frame = Vec::with_capacity(13 + bins.len());
                            frame.push(0x01u8);
                            frame.extend_from_slice(&pkt.center_freq_hz.to_le_bytes());
                            frame.extend_from_slice(&pkt.sample_rate_hz.to_le_bytes());
                            frame.extend_from_slice(&bins);
                            if ws_tx.send(Message::Binary(frame.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
            aud = async {
                match audio_rx.as_mut() {
                    Some(rx) => Some(rx.recv().await),
                    None => std::future::pending().await,
                }
            } => {
                match aud {
                    Some(Ok(_)) if !ctx.can_listen_token(session_token.as_deref()) => {
                        state.listeners.write().remove(&listener_id);
                        using_dynamic_slot = false;
                        audio_rx = None;
                    }
                    Some(Ok(samples)) if !samples.is_empty() => {
                        for &s in &samples {
                            pcm_batch.push((s * 32767.0).clamp(-32768.0, 32767.0) as i16);
                        }
                        if pcm_batch.len() >= audio_batch_target {
                            let mut frame = Vec::with_capacity(5 + pcm_batch.len() * 2);
                            frame.push(0x02u8);
                            frame.extend_from_slice(&audio_sr.to_le_bytes());
                            for &pcm in &pcm_batch {
                                frame.extend_from_slice(&pcm.to_le_bytes());
                            }
                            pcm_batch.clear();
                            if ws_tx.send(Message::Binary(frame.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(Err(broadcast::error::RecvError::Closed)) => {
                        audio_rx = None;
                    }
                    _ => {}
                }
            }
        }
    }

    state.listeners.write().remove(&listener_id);
    state.channel_metrics.write().remove(&listener_id);
}

#[derive(Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
enum LiveEvent {
    Transcript(openairwave_core::TranscriptEntry),
    Recording(openairwave_core::RecordingEntry),
    Aviation(openairwave_core::AviationMessage),
    Discovered(openairwave_core::AutoDiscoveredSignal),
}

async fn ws_events_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(ctx): State<AppCtx>,
) -> impl IntoResponse {
    let tok = extract_token(&headers);
    ws.on_upgrade(move |socket| handle_events_ws(socket, ctx, tok))
}

#[derive(Deserialize)]
struct EdgeWsQuery {
    #[serde(default)]
    token: Option<String>,
}

async fn ws_edge_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    Query(q): Query<EdgeWsQuery>,
    State(ctx): State<AppCtx>,
) -> impl IntoResponse {
    let expected = ctx.effective_admin_password();
    let provided = q
        .token
        .or_else(|| extract_token(&headers))
        .unwrap_or_default();
    if expected.is_empty() || !ct_eq(&provided, &expected) {
        return (StatusCode::UNAUTHORIZED, "Invalid OAW-Link edge token").into_response();
    }
    let st = Arc::clone(&ctx.state);
    ws.max_message_size(256 * 1024)
        .on_upgrade(move |socket| oaw_link::handle_edge_ws(socket, st))
        .into_response()
}

async fn handle_events_ws(mut socket: WebSocket, ctx: AppCtx, session_token: Option<String>) {
    let state = Arc::clone(&ctx.state);
    let mut tr_rx = state.transcript_tx.subscribe();
    let mut rec_rx = state.recording_tx.subscribe();
    let mut av_rx = state.aviation_tx.subscribe();
    let mut disc_rx = state.discovered_tx.subscribe();

    loop {
        let msg_opt = tokio::select! {
            res = tr_rx.recv() => match res {
                Ok(t) if ctx.can_listen_token(session_token.as_deref()) => serde_json::to_string(&LiveEvent::Transcript(t)).ok(),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
                _ => None,
            },
            res = rec_rx.recv() => match res {
                Ok(r) if ctx.can_listen_token(session_token.as_deref()) => serde_json::to_string(&LiveEvent::Recording(r)).ok(),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
                _ => None,
            },
            res = av_rx.recv() => match res {
                Ok(a) if ctx.can_listen_token(session_token.as_deref()) => serde_json::to_string(&LiveEvent::Aviation(a)).ok(),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
                _ => None,
            },
            res = disc_rx.recv() => match res {
                Ok(d) if ctx.can_listen_token(session_token.as_deref()) => serde_json::to_string(&LiveEvent::Discovered(d)).ok(),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
                _ => None,
            },
        };
        if let Some(txt) = msg_opt {
            if socket.send(Message::Text(txt.into())).await.is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::WaterfallPacket;

    #[test]
    fn waterfall_fusion_aligns_noise_floors_preserves_peaks_and_masks_dc() {
        // Primary: 128 MHz @ 24 MSPS (116..140 MHz), median floor = 30
        let mut p_bins = vec![30u8; 1024];
        // Companion: 126 MHz @ 16 MSPS (118..134 MHz), higher gain -> median floor = 52
        let mut c_bins = vec![52u8; 1024];
        // Add mild +-3 thermal noise ripple around 52 on companion; should NOT lift primary floor
        for (idx, b) in c_bins.iter_mut().enumerate() {
            *b = match idx % 4 {
                0 => 55,
                2 => 49,
                _ => 52,
            };
        }
        // Inject companion zero-IF DC spike at center (126.000 MHz -> bin 512)
        c_bins[511] = 220;
        c_bins[512] = 250;
        c_bins[513] = 215;

        // Inject real North aircraft signal at 122.000 MHz on companion (+40 u8 above floor 52 -> 92)
        let sig_freq_hz = 122_000_000.0;
        let c_sig_bin = (((sig_freq_hz - 118_000_000.0) / (16_000_000.0 / 1024.0)) as usize).min(1023);
        c_bins[c_sig_bin] = 92;

        // Inject South tower signal at 120.000 MHz on primary (+50 u8 above floor 30 -> 80)
        let p_tower_bin = (((120_000_000.0 - 116_000_000.0) / (24_000_000.0 / 1024.0)) as usize).min(1023);
        p_bins[p_tower_bin] = 80;

        let primary = WaterfallPacket {
            device_id: "primary-sdr".to_string(),
            center_freq_hz: 128_000_000,
            sample_rate_hz: 24_000_000,
            bins_u8: p_bins,
        };
        let companion = WaterfallPacket {
            device_id: "companion-sdr".to_string(),
            center_freq_hz: 126_000_000,
            sample_rate_hz: 16_000_000,
            bins_u8: c_bins,
        };

        let fused = fuse_waterfall_bins(&primary, &[companion]);
        assert_eq!(fused.len(), 1024);

        // 1. Companion DC spike around 126.000 MHz must be completely masked out (stays at primary floor 30)
        let p_dc_bin = (((126_000_000.0 - 116_000_000.0) / (24_000_000.0 / 1024.0)) as usize).min(1023);
        assert_eq!(fused[p_dc_bin], 30);

        // 2. Empty background bins inside 118..134 MHz must remain at primary floor 30 (zero band step!)
        let quiet_bin = (((124_000_000.0 - 116_000_000.0) / (24_000_000.0 / 1024.0)) as usize).min(1023);
        assert_eq!(fused[quiet_bin], 30);

        // 3. North aircraft peak at 122.000 MHz must appear on primary grid at floor_p (30) + SNR (~40) = ~70
        let p_sig_bin = (((sig_freq_hz - 116_000_000.0) / (24_000_000.0 / 1024.0)) as usize).min(1023);
        let peak = (p_sig_bin.saturating_sub(1)..=(p_sig_bin + 1).min(1023))
            .map(|i| fused[i])
            .max()
            .unwrap();
        assert!((68..=73).contains(&peak), "expected fused peak ~70, got {peak}");

        // 4. Primary South tower signal at 120.000 MHz is preserved untouched
        assert_eq!(fused[p_tower_bin], 80);
    }

    #[test]
    fn waterfall_fusion_interpolates_wider_companion_and_excludes_edges() {
        // Primary narrower than companion (p_bin_hz < c_bin_hz -> linear interpolation path)
        let primary = WaterfallPacket {
            device_id: "narrow-primary".to_string(),
            center_freq_hz: 120_000_000,
            sample_rate_hz: 2_400_000,
            bins_u8: vec![40u8; 1024],
        };
        let mut c_bins = vec![60u8; 1024];
        // Inject a strong peak at 120.500 MHz inside companion (116..124 MHz, 8 MSPS)
        let c_sig = (((120_500_000.0 - 116_000_000.0) / (8_000_000.0 / 1024.0)) as usize).min(1023);
        c_bins[c_sig] = 110; // +50 above floor 60 -> maps to 40 + 50 = 90
        c_bins[c_sig + 1] = 110;
        // Inject outer 2% edge-rolloff artifact in companion at bin 5 (should be excluded!)
        c_bins[5] = 240;
        let companion = WaterfallPacket {
            device_id: "wide-companion".to_string(),
            center_freq_hz: 120_000_000,
            sample_rate_hz: 8_000_000,
            bins_u8: c_bins,
        };
        let fused = fuse_waterfall_bins(&primary, &[companion]);
        let p_sig = (((120_500_000.0 - 118_800_000.0) / (2_400_000.0 / 1024.0)) as usize).min(1023);
        let peak = (p_sig.saturating_sub(2)..=(p_sig + 2).min(1023))
            .map(|i| fused[i])
            .max()
            .unwrap();
        assert!((88..=92).contains(&peak), "expected interpolated peak ~90, got {peak}");

        // Edge-margin test with same span so companion bin 5 aligns with primary bin 5
        let mut same_c = vec![60u8; 1024];
        same_c[5] = 240; // inside outer 2% (< 20.48)
        same_c[1018] = 240; // inside outer 2% (> 1002.5)
        let same_comp = WaterfallPacket {
            device_id: "same-span-comp".to_string(),
            center_freq_hz: 120_000_000,
            sample_rate_hz: 2_400_000,
            bins_u8: same_c,
        };
        let fused_edge = fuse_waterfall_bins(&primary, &[same_comp]);
        assert_eq!(fused_edge[5], 40, "left 2% edge rolloff should be excluded");
        assert_eq!(fused_edge[1018], 40, "right 2% edge rolloff should be excluded");
    }
}
