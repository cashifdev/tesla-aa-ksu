mod aa_bridge;
mod direct_bridge;
mod h264;
mod phone_health;
mod video_stats;

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{
        Path as AxumPath, Query, State,
        rejection::JsonRejection,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use axum_server::{
    accept::{Accept, DefaultAcceptor},
    tls_rustls::{RustlsAcceptor, RustlsConfig},
};
use bytes::Bytes;
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Mutex, broadcast};

use crate::aa_bridge::{
    KmActionError, KmIconError, KmState, PKT_DELTA, PKT_KEYFRAME, SharedBridgeState, VideoPreset,
    run_aa_connector, write_file_atomic,
};
use crate::direct_bridge::{
    DEFAULT_DIRECT_PORT, DEFAULT_DISPLAY_SERVER_DEX, DirectConfig, run_direct_connector,
};
use crate::phone_health::PhoneHealthSnapshot;
use crate::video_stats::{VideoStats, VideoStatsSnapshot, Window};

const INDEX_HTML: &str = include_str!("../web/index.html");

/// Server -> browser heartbeat (WS ping + live status JSON).
const WS_HEARTBEAT: Duration = Duration::from_secs(5);
/// Drop a browser that has not sent anything (incl. automatic pongs) for this long.
const WS_DEAD_AFTER_MS: u64 = 25_000;
/// Bounded WS write timeouts so a stalled Wi-Fi socket drops cleanly instead of choking forever.
const WS_SEND_VIDEO_TIMEOUT: Duration = Duration::from_millis(5000);
const WS_SEND_CTRL_TIMEOUT: Duration = Duration::from_millis(5000);
/// If a live delta frame sat in the broadcast ring longer than this, switch to IDR recovery.
const WS_STALE_DELTA_AGE: Duration = Duration::from_millis(1800);
/// Periodic video pipeline telemetry interval (silent while idle/paused).
const VIDEO_STATS_INTERVAL: Duration = Duration::from_secs(10);
/// Android Auto keycodes the browser UI is allowed to inject (matches InputConfiguration).
const ALLOWED_KEYCODES: [u32; 7] = [3, 4, 84, 85, 87, 88, 231];

#[derive(Parser, Debug)]
#[command(name = "tesla-aa-daemon", about = "KernelSU Android Auto to Tesla HTTPS/WebCodecs bridge")]
struct Args {
    /// Android Auto Head Unit Server TCP address
    #[arg(long, default_value = "127.0.0.1:5277")]
    aa_addr: String,

    /// HTTPS bind address (intercepted from port 443 via iptables)
    #[arg(long, default_value = "0.0.0.0:8443")]
    https_listen: String,

    /// Optional plain HTTP bind address for local debug/health/redirect
    #[arg(long, default_value = "127.0.0.1:8080")]
    http_listen: String,

    /// TLS certificate PEM path (Let's Encrypt fullchain.pem)
    #[arg(long)]
    cert: Option<PathBuf>,

    /// TLS private key PEM path (Let's Encrypt privkey.pem)
    #[arg(long)]
    key: Option<PathBuf>,

    /// Domain name used for fallback self-signed cert if --cert/--key are omitted
    #[arg(long, default_value = "aa.example.com")]
    domain: String,

    /// Video resolution preset: 480p, 720p, 1080p, 1440p
    #[arg(long, default_value = "720p")]
    resolution: String,

    /// Target video FPS: 30 or 60
    #[arg(long, default_value_t = 60)]
    fps: u16,

    /// Display DPI reported to Android Auto
    #[arg(long, default_value_t = 160)]
    dpi: u16,

    /// Register AAP audio sinks (default false so audio stays on Tesla Bluetooth)
    #[arg(long, default_value_t = false)]
    audio_sinks: bool,

    /// Persistent JSON file storing the last detected landscape Tesla viewport
    #[arg(long, default_value = "/data/adb/tesla_aa_ksu/viewport.json")]
    viewport_file: PathBuf,

    /// Persistent shell config file shared with KernelSU module and WebUI
    #[arg(long, default_value = "/data/adb/tesla_aa_ksu/config.env")]
    config_file: PathBuf,

    /// Left-hand drive layout (true = dock on left, false = dock on right)
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    left_hand: bool,

    /// Hide Android Auto's duplicate status clock
    #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
    hide_clock: bool,

    /// Screen aspect mode: "full" (auto Tesla margins) or "16_9" (widescreen Coolwalk)
    #[arg(long, default_value = "full")]
    screen_mode: String,

    /// Persisted Android Auto night/dark mode state
    #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
    night_mode: bool,

    /// Operating mode: "aa" (Android Auto) or "apps" (Direct Root Apps Mode)
    #[arg(long, default_value = "aa")]
    mode: String,

    /// Target H.264 bitrate in kbps for Direct Apps Mode (1000..=10000)
    #[arg(long, default_value_t = 2500)]
    apps_bitrate: u32,

    /// Path to compiled VirtualDisplayServer.dex helper (used in Direct Apps Mode)
    #[arg(long, default_value = DEFAULT_DISPLAY_SERVER_DEX)]
    display_server_dex: PathBuf,

    /// Local TCP port for VirtualDisplayServer in Direct Apps Mode
    #[arg(long, default_value_t = DEFAULT_DIRECT_PORT)]
    direct_port: u16,
}

#[derive(Clone)]
struct AppState {
    bridge: Arc<SharedBridgeState>,
    config_file: PathBuf,
    /// Serializes read-modify-write cycles of config.env (POST /api/config vs night toggles).
    config_lock: Arc<Mutex<()>>,
    mode: String,
    apps_bitrate_kbps: u32,
    resolution_name: String,
    audio_sinks: bool,
    left_hand: bool,
    hide_clock: bool,
    screen_mode: String,
}

#[derive(Serialize)]
struct StatusResponse {
    version: &'static str,
    uptime_s: u64,
    mode: String,
    apps_bitrate_kbps: u32,
    launcher_visible: bool,
    aa_connected: bool,
    video_ready: bool,
    video_paused: bool,
    active_clients: u64,
    width: u16,
    height: u16,
    margin_w: u16,
    margin_h: u16,
    active_w: u16,
    active_h: u16,
    resolution: String,
    fps: u16,
    dpi: u16,
    frames_rx: u64,
    bytes_rx: u64,
    has_sps_pps: bool,
    gop_frames: usize,
    night_mode: bool,
    screen_mode: String,
    left_hand: bool,
    hide_clock: bool,
    audio_sinks: bool,
    video: VideoStatsSnapshot,
    phone: PhoneHealthSnapshot,
}

/// Body accepted by `POST /api/config`.
#[derive(Deserialize)]
struct UiConfigPayload {
    #[serde(default = "default_mode")]
    mode: String,
    #[serde(default = "default_apps_bitrate")]
    apps_bitrate_kbps: u32,
    resolution: String,
    fps: u16,
    dpi: u16,
    audio_sinks: bool,
    #[serde(default = "default_true")]
    left_hand: bool,
    #[serde(default)]
    hide_clock: bool,
    #[serde(default = "default_screen_mode")]
    screen_mode: String,
}

/// Response of `GET /api/config` (persisted values + whether a restart is pending).
#[derive(Serialize, PartialEq)]
struct UiConfigView {
    mode: String,
    apps_bitrate_kbps: u32,
    resolution: String,
    fps: u16,
    dpi: u16,
    audio_sinks: bool,
    left_hand: bool,
    hide_clock: bool,
    screen_mode: String,
    night_mode: bool,
    /// Saved config differs from what the running daemon was started with.
    pending_restart: bool,
}

fn default_true() -> bool {
    true
}
fn default_screen_mode() -> String {
    "full".into()
}
fn default_mode() -> String {
    "aa".into()
}
fn default_apps_bitrate() -> u32 {
    2500
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClientJsonCmd {
    #[serde(rename = "key")]
    Key { code: u32 },
    #[serde(rename = "smart_home")]
    SmartHome,
    #[serde(rename = "smart_back")]
    SmartBack,
    #[serde(rename = "aa_home")]
    AaHome,
    #[serde(rename = "night")]
    Night { enabled: bool },
    #[serde(rename = "keyframe")]
    Keyframe,
    #[serde(rename = "viewport")]
    Viewport { w: u16, h: u16 },
    #[serde(rename = "move_pip")]
    MovePip {
        task_id: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        #[serde(default)]
        r#final: bool,
    },
}

#[derive(Deserialize)]
struct KmActionPayload {
    action: String,
    task_id: Option<u32>,
    component: Option<String>,
    package: Option<String>,
    x: Option<i32>,
    y: Option<i32>,
    w: Option<i32>,
    h: Option<i32>,
    #[serde(default)]
    r#final: Option<bool>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn api_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "ok": false, "error": msg.into() }))).into_response()
}

fn bool_str(b: bool) -> String {
    if b { "true" } else { "false" }.into()
}

async fn index_handler() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn status_handler(State(app): State<AppState>) -> Json<StatusResponse> {
    let state = &app.bridge;
    let (has_sps_pps, gop_frames) = {
        let cache = state.codec_cache.read().await;
        (cache.combined_pkt.is_some(), cache.gop_frames.len())
    };
    let l = *state.layout.read().await;
    Json(StatusResponse {
        version: env!("CARGO_PKG_VERSION"),
        uptime_s: state.started_at.elapsed().as_secs(),
        mode: app.mode.clone(),
        apps_bitrate_kbps: state.current_apps_bitrate_kbps(),
        launcher_visible: state.is_launcher_visible(),
        aa_connected: state.aa_connected.load(Ordering::Relaxed),
        video_ready: state.video_ready.load(Ordering::Relaxed),
        video_paused: state.video_paused.load(Ordering::Relaxed),
        active_clients: state.active_clients.load(Ordering::Relaxed),
        width: l.width,
        height: l.height,
        margin_w: l.margin_w,
        margin_h: l.margin_h,
        active_w: l.active_w,
        active_h: l.active_h,
        resolution: app.resolution_name.clone(),
        fps: state.preset.fps,
        dpi: state.preset.dpi,
        frames_rx: state.frames_rx.load(Ordering::Relaxed),
        bytes_rx: state.bytes_rx.load(Ordering::Relaxed),
        has_sps_pps,
        gop_frames,
        night_mode: state.night_mode.load(Ordering::Relaxed),
        screen_mode: state.screen_mode.clone(),
        left_hand: app.left_hand,
        hide_clock: app.hide_clock,
        audio_sinks: app.audio_sinks,
        video: state.video_stats.snapshot(),
        phone: state.phone_health.snapshot(),
    })
}

fn read_env_map(path: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Ok(txt) = std::fs::read_to_string(path) {
        for line in txt.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim().to_string();
                let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
                map.insert(key, val);
            }
        }
    }
    map
}

fn is_valid_env_key(k: &str) -> bool {
    let mut chars = k.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Serialize the env map; values are stripped of anything that could break out of a
/// double-quoted POSIX sh string, because ctl.sh *sources* this file.
fn write_env_map(path: &Path, map: &BTreeMap<String, String>) -> std::io::Result<()> {
    let mut out = String::from("# Tesla Android Auto (KSU) Configuration\n");
    for (k, v) in map {
        if !is_valid_env_key(k) {
            log::warn!("Dropping invalid config key {:?}", k);
            continue;
        }
        let safe_v: String = v
            .chars()
            .filter(|c| !matches!(c, '"' | '`' | '$' | '\\') && !c.is_control())
            .collect();
        out.push_str(&format!("{}=\"{}\"\n", k, safe_v));
    }
    write_file_atomic(path, out.as_bytes())
}

/// Atomically merge `updates` into config.env (serialized + off the async executor).
async fn persist_env(app: &AppState, updates: Vec<(&'static str, String)>) -> std::io::Result<()> {
    let _guard = app.config_lock.lock().await;
    let path = app.config_file.clone();
    tokio::task::spawn_blocking(move || {
        let mut map = read_env_map(&path);
        for (k, v) in updates {
            map.insert(k.to_string(), v);
        }
        write_env_map(&path, &map)
    })
    .await
    .map_err(std::io::Error::other)?
}

fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

async fn get_config_handler(State(app): State<AppState>) -> Json<UiConfigView> {
    let path = app.config_file.clone();
    let map = tokio::task::spawn_blocking(move || read_env_map(&path))
        .await
        .unwrap_or_default();
    let mode = map
        .get("MODE")
        .map(|s| if s.eq_ignore_ascii_case("apps") { "apps".to_string() } else { "aa".to_string() })
        .unwrap_or_else(|| app.mode.clone());
    let apps_bitrate_kbps = map
        .get("APPS_BITRATE")
        .and_then(|s| s.parse::<u32>().ok())
        .map(|b| b.clamp(1000, 10000))
        .unwrap_or(app.apps_bitrate_kbps);
    let resolution = map
        .get("RESOLUTION")
        .cloned()
        .unwrap_or_else(|| app.resolution_name.clone());
    let fps = map
        .get("FPS")
        .and_then(|s| s.parse::<u16>().ok())
        .map(|f| if f <= 30 { 30 } else { 60 })
        .unwrap_or(app.bridge.preset.fps);
    let dpi = map
        .get("DPI")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(app.bridge.preset.dpi);
    let get_bool = |k: &str, dflt: bool| map.get(k).and_then(|s| parse_bool(s)).unwrap_or(dflt);
    let audio_sinks = get_bool("AUDIO_SINKS", app.audio_sinks);
    let left_hand = get_bool("LEFT_HAND", app.left_hand);
    let hide_clock = get_bool("HIDE_CLOCK", app.hide_clock);
    let night_mode = app.bridge.night_mode.load(Ordering::Relaxed);
    let screen_mode = map
        .get("SCREEN_MODE")
        .cloned()
        .unwrap_or_else(|| app.screen_mode.clone());
    let running_bitrate = app.bridge.current_apps_bitrate_kbps();
    let pending_restart = mode != app.mode
        || apps_bitrate_kbps != running_bitrate
        || resolution != app.resolution_name
        || fps != app.bridge.preset.fps
        || dpi != app.bridge.preset.dpi
        || audio_sinks != app.audio_sinks
        || left_hand != app.left_hand
        || hide_clock != app.hide_clock
        || screen_mode != app.bridge.screen_mode;
    Json(UiConfigView {
        mode,
        apps_bitrate_kbps,
        resolution,
        fps,
        dpi,
        audio_sinks,
        left_hand,
        hide_clock,
        screen_mode,
        night_mode,
        pending_restart,
    })
}

async fn post_config_handler(
    State(app): State<AppState>,
    payload: Result<Json<UiConfigPayload>, JsonRejection>,
) -> Response {
    let Json(payload) = match payload {
        Ok(p) => p,
        Err(rej) => return api_error(rej.status(), format!("Invalid config JSON: {}", rej.body_text())),
    };
    let mode = match payload.mode.as_str() {
        m @ ("aa" | "apps") => m,
        other => return api_error(StatusCode::BAD_REQUEST, format!("Unsupported mode '{}'", other)),
    };
    if !(1000..=10000).contains(&payload.apps_bitrate_kbps) {
        return api_error(
            StatusCode::BAD_REQUEST,
            format!("Bitrate {} kbps out of range 1000-10000", payload.apps_bitrate_kbps),
        );
    }
    let apps_bitrate_kbps = payload.apps_bitrate_kbps;
    let res = match payload.resolution.as_str() {
        r @ ("480p" | "720p" | "1080p") => r,
        other => return api_error(StatusCode::BAD_REQUEST, format!("Unsupported resolution '{}'", other)),
    };
    if payload.fps == 0 || payload.fps > 120 {
        return api_error(StatusCode::BAD_REQUEST, format!("Unsupported fps {}", payload.fps));
    }
    let fps: u16 = if payload.fps <= 30 { 30 } else { 60 };
    if !(100..=320).contains(&payload.dpi) {
        return api_error(StatusCode::BAD_REQUEST, format!("DPI {} out of range 100-320", payload.dpi));
    }
    let dpi = payload.dpi;
    let screen_mode = match payload.screen_mode.as_str() {
        m @ ("full" | "16_9") => m,
        other => return api_error(StatusCode::BAD_REQUEST, format!("Unsupported screen mode '{}'", other)),
    };

    if app.bridge.exit_requested.load(Ordering::Relaxed) {
        return api_error(StatusCode::SERVICE_UNAVAILABLE, "Bridge is already restarting");
    }

    let updates = vec![
        ("MODE", mode.to_string()),
        ("APPS_BITRATE", apps_bitrate_kbps.to_string()),
        ("RESOLUTION", res.to_string()),
        ("FPS", fps.to_string()),
        ("DPI", dpi.to_string()),
        ("AUDIO_SINKS", bool_str(payload.audio_sinks)),
        ("LEFT_HAND", bool_str(payload.left_hand)),
        ("HIDE_CLOCK", bool_str(payload.hide_clock)),
        ("SCREEN_MODE", screen_mode.to_string()),
    ];
    if let Err(e) = persist_env(&app, updates).await {
        log::error!("Failed to write {:?}: {}", app.config_file, e);
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to save config: {}", e));
    }

    let running_bitrate = app.bridge.current_apps_bitrate_kbps();
    let only_bitrate_changed = mode == "apps"
        && app.mode == "apps"
        && apps_bitrate_kbps != running_bitrate
        && res == app.resolution_name
        && fps == app.bridge.preset.fps
        && dpi == app.bridge.preset.dpi
        && payload.audio_sinks == app.audio_sinks
        && payload.left_hand == app.left_hand
        && payload.hide_clock == app.hide_clock
        && screen_mode == app.bridge.screen_mode;
    if only_bitrate_changed {
        log::info!(
            "Applying Direct Apps bitrate live: {} -> {} kbps (no restart)",
            running_bitrate,
            apps_bitrate_kbps
        );
        app.bridge.set_apps_bitrate_live(apps_bitrate_kbps).await;
        let _ = app.bridge.config_tx.send(app.bridge.config_json().await);
        return (StatusCode::OK, Json(json!({ "ok": true, "restarting": false, "live": true })))
            .into_response();
    }

    let unchanged = mode == app.mode
        && apps_bitrate_kbps == running_bitrate
        && res == app.resolution_name
        && fps == app.bridge.preset.fps
        && dpi == app.bridge.preset.dpi
        && payload.audio_sinks == app.audio_sinks
        && payload.left_hand == app.left_hand
        && payload.hide_clock == app.hide_clock
        && screen_mode == app.bridge.screen_mode;
    if unchanged {
        log::info!("Config saved from Tesla browser UI (unchanged -> no restart)");
        return (StatusCode::OK, Json(json!({ "ok": true, "restarting": false, "unchanged": true })))
            .into_response();
    }

    log::info!(
        "Config updated from Tesla browser UI: mode={} bitrate={}k res={} fps={} dpi={} lhd={} clock_hide={} screen={} -> restarting daemon",
        mode,
        apps_bitrate_kbps,
        res,
        fps,
        dpi,
        payload.left_hand,
        payload.hide_clock,
        screen_mode
    );
    // Response is flushed before the graceful shutdown kicks in (see request_exit).
    app.bridge.request_exit(0, "config");
    (StatusCode::OK, Json(json!({ "ok": true, "restarting": true }))).into_response()
}

async fn reset_aa_handler(State(app): State<AppState>) -> Response {
    if app.bridge.exit_requested.load(Ordering::Relaxed) {
        return api_error(StatusCode::SERVICE_UNAVAILABLE, "Bridge is already restarting");
    }
    if app.bridge.is_apps_mode() {
        log::warn!("Direct Apps display reset requested from Tesla browser UI -> exiting (0)");
        app.bridge.request_exit(0, "reset");
    } else {
        log::warn!("AA reset requested from Tesla browser UI -> exiting (42)");
        app.bridge.request_exit(42, "reset");
    }
    (StatusCode::ACCEPTED, Json(json!({ "ok": true, "resetting": true }))).into_response()
}

fn km_action_error_response(err: KmActionError) -> Response {
    match err {
        KmActionError::BadRequest(m) => api_error(StatusCode::BAD_REQUEST, m),
        KmActionError::Forbidden(m) => api_error(StatusCode::FORBIDDEN, m),
        KmActionError::NotFound(m) => api_error(StatusCode::NOT_FOUND, m),
        KmActionError::NotActive(m) => api_error(StatusCode::CONFLICT, m),
        KmActionError::Busy(m) => api_error(StatusCode::TOO_MANY_REQUESTS, m),
        KmActionError::Failed(m) => api_error(StatusCode::INTERNAL_SERVER_ERROR, m),
    }
}

async fn km_apps_handler(State(app): State<AppState>) -> Json<KmState> {
    Json(app.bridge.get_km_state().await)
}

async fn km_icon_handler(
    State(app): State<AppState>,
    AxumPath(pkg): AxumPath<String>,
) -> Response {
    match app.bridge.get_or_extract_km_icon(&pkg).await {
        Ok(png_bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("image/png")),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=86400"),
                ),
                (
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                ),
            ],
            png_bytes,
        )
            .into_response(),
        Err(KmIconError::BadRequest(m)) => api_error(StatusCode::BAD_REQUEST, m),
        Err(KmIconError::NotFound(m)) => api_error(StatusCode::NOT_FOUND, m),
        Err(KmIconError::Failed(m)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, m),
    }
}

#[derive(Deserialize, Default)]
struct InstalledAppsQuery {
    #[serde(default)]
    force: Option<String>,
}

async fn installed_apps_handler(
    State(app): State<AppState>,
    Query(q): Query<InstalledAppsQuery>,
) -> Response {
    let force = q
        .force
        .as_deref()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    match app.bridge.direct_installed_apps(force).await {
        Ok(apps) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "mode": app.mode,
                "apps": apps,
            })),
        )
            .into_response(),
        Err(e) => api_error(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

async fn km_action_handler(
    State(app): State<AppState>,
    payload: Result<Json<KmActionPayload>, JsonRejection>,
) -> Response {
    let Json(req) = match payload {
        Ok(p) => p,
        Err(rej) => {
            return api_error(
                rej.status(),
                format!("Invalid app action JSON: {}", rej.body_text()),
            );
        }
    };

    match req.action.as_str() {
        "launch" => {
            let Some(comp) = req.component.as_deref() else {
                return api_error(StatusCode::BAD_REQUEST, "Missing component");
            };
            match app.bridge.direct_launch(comp).await {
                Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
                Err(e) => km_action_error_response(e),
            }
        }
        "focus" => match app
            .bridge
            .km_focus(req.component.as_deref(), req.task_id)
            .await
        {
            Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
            Err(e) => km_action_error_response(e),
        },
        "minimize" => match app.bridge.km_minimize(req.task_id).await {
            Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
            Err(e) => km_action_error_response(e),
        },
        "move_pip" | "resize_task" => {
            let (Some(tid), Some(x), Some(y), Some(w), Some(h)) =
                (req.task_id, req.x, req.y, req.w, req.h)
            else {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "Missing task_id, x, y, w, or h for move_pip",
                );
            };
            let is_final = req.r#final.unwrap_or(true);
            match app.bridge.km_move_pip(tid, x, y, w, h, is_final).await {
                Ok(bounds) => {
                    (StatusCode::OK, Json(json!({ "ok": true, "bounds": bounds }))).into_response()
                }
                Err(e) => km_action_error_response(e),
            }
        }
        "close" => match app
            .bridge
            .km_close(
                req.task_id,
                req.package.as_deref(),
                req.component.as_deref(),
            )
            .await
        {
            Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
            Err(e) => km_action_error_response(e),
        },
        "home" => {
            app.bridge.smart_home().await;
            (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
        }
        "back" => {
            app.bridge.smart_back().await;
            (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
        }
        "aa_home" => {
            app.bridge.send_keycode(3).await;
            (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
        }
        other => api_error(
            StatusCode::BAD_REQUEST,
            format!("Unsupported app action '{}'", other),
        ),
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(app): State<AppState>) -> Response {
    if app.bridge.exit_requested.load(Ordering::Relaxed) {
        return api_error(StatusCode::SERVICE_UNAVAILABLE, "Bridge is restarting");
    }
    ws.max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_upgrade(move |socket| handle_ws(socket, app))
}

/// Keeps `active_clients` exact on every exit path and schedules the idle pause.
struct ClientGuard(Arc<SharedBridgeState>);

impl Drop for ClientGuard {
    fn drop(&mut self) {
        let left = self
            .0
            .active_clients
            .fetch_sub(1, Ordering::Relaxed)
            .saturating_sub(1);
        log::info!("Tesla browser WS disconnected (active={})", left);
        if left == 0 {
            self.0.schedule_idle_pause();
        }
    }
}

/// Decode a binary touch frame: `[0x10, action, action_idx, count, (id, x_hi, x_lo, y_hi, y_lo)*]`.
fn parse_touch(data: &[u8]) -> Option<(u8, u32, Vec<(u32, u32, u32)>)> {
    if data.len() < 4 || data[0] != 0x10 {
        return None;
    }
    let action = data[1];
    let action_idx = data[2] as u32;
    let count = data[3] as usize;
    if count == 0 || count > 10 || data.len() < 4 + count * 5 || action_idx as usize >= count {
        return None;
    }
    let pts = data[4..4 + count * 5]
        .chunks_exact(5)
        .map(|c| {
            (
                c[0] as u32,
                u16::from_be_bytes([c[1], c[2]]) as u32,
                u16::from_be_bytes([c[3], c[4]]) as u32,
            )
        })
        .collect();
    Some((action, action_idx, pts))
}

async fn ws_send_bounded(
    ws_tx: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    msg: Message,
    timeout: Duration,
    stats: &VideoStats,
) -> bool {
    match tokio::time::timeout(timeout, ws_tx.send(msg)).await {
        Ok(Ok(())) => true,
        Ok(Err(_)) => false,
        Err(_) => {
            stats.ws_send_timeouts.fetch_add(1, Ordering::Relaxed);
            log::warn!(
                "Tesla browser WS send timed out after {:?} -> dropping stalled connection",
                timeout
            );
            false
        }
    }
}

async fn handle_ws(socket: WebSocket, app: AppState) {
    let state = app.bridge.clone();
    state.cancel_idle_pause();
    let prev_clients = state.active_clients.fetch_add(1, Ordering::Relaxed);
    let _guard = ClientGuard(state.clone());
    log::info!("Tesla browser WS connected (active={})", prev_clients + 1);
    state.resume_video_if_paused().await;

    let (mut ws_tx, mut ws_rx) = socket.split();

    // Subscribe BEFORE snapshotting the GOP so no frame can fall into a gap.
    let mut video_rx = state.video_tx.subscribe();
    let mut cfg_rx = state.config_tx.subscribe();

    let cfg_json = state.config_json().await;
    if !ws_send_bounded(
        &mut ws_tx,
        Message::Text(cfg_json.into()),
        WS_SEND_CTRL_TIMEOUT,
        &state.video_stats,
    )
    .await
        || !ws_send_bounded(
            &mut ws_tx,
            Message::Text(state.status_json().into()),
            WS_SEND_CTRL_TIMEOUT,
            &state.video_stats,
        )
        .await
    {
        return;
    }

    // Only burst a COMPLETE, unbroken GOP starting from an IDR keyframe.
    // Never send an isolated stale IDR followed by live deltas (causes H.264 smearing/ghosting!).
    let (cfg_pkt, gop_snapshot, need_kf) = {
        let cache = state.codec_cache.read().await;
        if cache.gop_complete && !cache.gop_frames.is_empty() {
            (cache.combined_pkt.clone(), cache.gop_frames.clone(), false)
        } else {
            (cache.combined_pkt.clone(), Vec::new(), true)
        }
    };

    if let Some(pkt) = cfg_pkt {
        if !ws_send_bounded(
            &mut ws_tx,
            Message::Binary(pkt),
            WS_SEND_VIDEO_TIMEOUT,
            &state.video_stats,
        )
        .await
        {
            return;
        }
    }
    let mut last_burst_seq: u64 = 0;
    if !gop_snapshot.is_empty() {
        state.video_stats.ws_gop_bursts.fetch_add(1, Ordering::Relaxed);
    }
    for vp in gop_snapshot {
        last_burst_seq = vp.seq;
        if !ws_send_bounded(
            &mut ws_tx,
            Message::Binary(vp.bytes),
            WS_SEND_VIDEO_TIMEOUT,
            &state.video_stats,
        )
        .await
        {
            return;
        }
    }
    let mut await_keyframe = need_kf;
    if need_kf {
        let kf_state = state.clone();
        tokio::spawn(async move {
            kf_state.request_keyframe().await;
        });
    }

    let last_rx_ms = Arc::new(AtomicU64::new(now_ms()));

    let send_state = state.clone();
    let send_last_rx = last_rx_ms.clone();
    let mut send_task = tokio::spawn(async move {
        let mut heartbeat =
            tokio::time::interval_at(tokio::time::Instant::now() + WS_HEARTBEAT, WS_HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                res = video_rx.recv() => {
                    match res {
                        Ok(vp) => {
                            // Deduplicate exact frames already sent in the GOP burst
                            if vp.seq <= last_burst_seq {
                                continue;
                            }
                            // After a broadcast lag, stale queue, or incomplete GOP, drop deltas until a clean IDR keyframe
                            if await_keyframe {
                                if vp.kind == PKT_DELTA {
                                    send_state.video_stats.ws_gate_skips.fetch_add(1, Ordering::Relaxed);
                                    continue;
                                }
                                if vp.kind == PKT_KEYFRAME {
                                    await_keyframe = false;
                                }
                            } else if vp.kind == PKT_DELTA && vp.enqueued_at.elapsed() > WS_STALE_DELTA_AGE {
                                // Stale-queue recovery: never drop a lone delta; gate all deltas until fresh IDR.
                                send_state.video_stats.ws_stale_recoveries.fetch_add(1, Ordering::Relaxed);
                                send_state.video_stats.ws_gate_skips.fetch_add(1, Ordering::Relaxed);
                                log::warn!(
                                    "WS delta aged {}ms > {}ms -> gating until fresh IDR keyframe",
                                    vp.enqueued_at.elapsed().as_millis(),
                                    WS_STALE_DELTA_AGE.as_millis()
                                );
                                await_keyframe = true;
                                let kf_state = send_state.clone();
                                tokio::spawn(async move {
                                    kf_state.request_keyframe().await;
                                });
                                continue;
                            }
                            if !ws_send_bounded(
                                &mut ws_tx,
                                Message::Binary(vp.bytes),
                                WS_SEND_VIDEO_TIMEOUT,
                                &send_state.video_stats,
                            )
                            .await
                            {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            send_state.video_stats.ws_lag_events.fetch_add(1, Ordering::Relaxed);
                            send_state.video_stats.ws_lagged_frames.fetch_add(skipped, Ordering::Relaxed);
                            log::warn!("WS client lagged by {} frames -> awaiting fresh IDR keyframe (no corruption)", skipped);
                            await_keyframe = true;
                            let kf_state = send_state.clone();
                            tokio::spawn(async move {
                                kf_state.request_keyframe().await;
                            });
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                res = cfg_rx.recv() => {
                    match res {
                        Ok(cfg_msg) => {
                            if !ws_send_bounded(
                                &mut ws_tx,
                                Message::Text(cfg_msg.into()),
                                WS_SEND_CTRL_TIMEOUT,
                                &send_state.video_stats,
                            )
                            .await
                            {
                                break;
                            }
                        }
                        // Missed config updates: resend the current authoritative config
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let cfg = send_state.config_json().await;
                            if !ws_send_bounded(
                                &mut ws_tx,
                                Message::Text(cfg.into()),
                                WS_SEND_CTRL_TIMEOUT,
                                &send_state.video_stats,
                            )
                            .await
                            {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = heartbeat.tick() => {
                    let idle = now_ms().saturating_sub(send_last_rx.load(Ordering::Relaxed));
                    if idle > WS_DEAD_AFTER_MS {
                        log::warn!("Tesla browser WS silent for {}ms -> dropping dead connection", idle);
                        break;
                    }
                    if !ws_send_bounded(
                        &mut ws_tx,
                        Message::Ping(Bytes::new()),
                        WS_SEND_CTRL_TIMEOUT,
                        &send_state.video_stats,
                    )
                    .await
                        || !ws_send_bounded(
                            &mut ws_tx,
                            Message::Text(send_state.status_json().into()),
                            WS_SEND_CTRL_TIMEOUT,
                            &send_state.video_stats,
                        )
                        .await
                    {
                        break;
                    }
                }
            }
        }
        let _ = ws_tx.close().await;
    });

    let recv_state = state.clone();
    let recv_app = app.clone();
    let mut recv_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_rx.next().await {
            last_rx_ms.store(now_ms(), Ordering::Relaxed);
            match msg {
                Message::Binary(data) => {
                    if let Some((action, action_idx, pts)) = parse_touch(&data) {
                        recv_state.send_touch(action, action_idx, &pts).await;
                    }
                }
                Message::Text(txt) => {
                    let Ok(cmd) = serde_json::from_str::<ClientJsonCmd>(&txt) else {
                        continue;
                    };
                    match cmd {
                        ClientJsonCmd::Key { code } => {
                            if ALLOWED_KEYCODES.contains(&code) {
                                recv_state.send_keycode(code).await;
                            } else {
                                log::debug!("Ignoring non-whitelisted keycode {}", code);
                            }
                        }
                        ClientJsonCmd::SmartHome => {
                            // Spawned so a slow `dumpsys` can never block touch input.
                            let st = recv_state.clone();
                            tokio::spawn(async move { st.smart_home().await });
                        }
                        ClientJsonCmd::SmartBack => {
                            // Spawned so `dumpsys`/`input` can never block touch input.
                            let st = recv_state.clone();
                            tokio::spawn(async move { st.smart_back().await });
                        }
                        ClientJsonCmd::AaHome => {
                            recv_state.send_keycode(3).await;
                        }
                        ClientJsonCmd::Night { enabled } => {
                            recv_state.set_night_mode(enabled).await;
                            let _ = recv_state.config_tx.send(recv_state.config_json().await);
                            let app = recv_app.clone();
                            tokio::spawn(async move {
                                if let Err(e) = persist_env(&app, vec![("NIGHT_MODE", bool_str(enabled))]).await {
                                    log::warn!("Failed to persist NIGHT_MODE: {}", e);
                                }
                            });
                        }
                        ClientJsonCmd::Keyframe => {
                            let st = recv_state.clone();
                            tokio::spawn(async move { st.request_keyframe().await });
                        }
                        ClientJsonCmd::Viewport { w, h } => {
                            recv_state.update_viewport(w, h).await;
                        }
                        ClientJsonCmd::MovePip {
                            task_id,
                            x,
                            y,
                            w,
                            h,
                            r#final,
                        } => {
                            recv_state
                                .send_move_pip_fast(task_id, x, y, w, h, r#final)
                                .await;
                        }
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    // When either half finishes, abort the other so no task (and broadcast receiver) leaks.
    tokio::select! {
        _ = &mut send_task => recv_task.abort(),
        _ = &mut recv_task => send_task.abort(),
    }
}

/// Tune accepted client TCP sockets for real-time H.264 streaming over car Wi-Fi:
/// disable Nagle (`TCP_NODELAY`) and bound kernel send buffering (`TCP_NOTSENT_LOWAT`, `SO_SNDBUF`).
fn tune_tcp_low_latency(stream: &tokio::net::TcpStream) {
    if let Err(e) = stream.set_nodelay(true) {
        log::debug!("Failed to set TCP_NODELAY: {}", e);
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        static WARNED_LOWAT: AtomicBool = AtomicBool::new(false);
        static WARNED_SNDBUF: AtomicBool = AtomicBool::new(false);
        let fd = stream.as_raw_fd();

        let lowat: libc::c_int = 64 * 1024;
        let rc_lowat = unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_NOTSENT_LOWAT,
                (&lowat as *const libc::c_int).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc_lowat != 0 && !WARNED_LOWAT.swap(true, Ordering::Relaxed) {
            log::debug!(
                "setsockopt(TCP_NOTSENT_LOWAT={}) failed: {}",
                lowat,
                std::io::Error::last_os_error()
            );
        }

        let sndbuf: libc::c_int = 256 * 1024;
        let rc_sndbuf = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&sndbuf as *const libc::c_int).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc_sndbuf != 0 && !WARNED_SNDBUF.swap(true, Ordering::Relaxed) {
            log::debug!(
                "setsockopt(SO_SNDBUF={}) failed: {}",
                sndbuf,
                std::io::Error::last_os_error()
            );
        }
    }
}

/// Custom `axum_server` TCP acceptor that applies low-latency socket options before TLS.
#[derive(Clone, Copy, Debug, Default)]
struct LowLatencyAcceptor {
    inner: DefaultAcceptor,
}

impl LowLatencyAcceptor {
    fn new() -> Self {
        Self {
            inner: DefaultAcceptor::new(),
        }
    }
}

impl<S> Accept<tokio::net::TcpStream, S> for LowLatencyAcceptor {
    type Stream = tokio::net::TcpStream;
    type Service = S;
    type Future = std::future::Ready<std::io::Result<(Self::Stream, Self::Service)>>;

    fn accept(&self, stream: tokio::net::TcpStream, service: S) -> Self::Future {
        tune_tcp_low_latency(&stream);
        self.inner.accept(stream, service)
    }
}

async fn self_signed_tls(domain: &str) -> RustlsConfig {
    log::warn!(
        "Generating temporary self-signed TLS cert for '{}' (local testing only)",
        domain
    );
    let certified = rcgen::generate_simple_self_signed(vec![
        domain.to_string(),
        "localhost".into(),
        "127.0.0.1".into(),
    ])
    .expect("Failed to generate self-signed certificate");
    let cert_pem = certified.cert.pem().into_bytes();
    let key_pem = certified.key_pair.serialize_pem().into_bytes();
    RustlsConfig::from_pem(cert_pem, key_pem)
        .await
        .expect("Failed to build RustlsConfig from self-signed cert")
}

async fn load_or_generate_tls(args: &Args) -> RustlsConfig {
    if let (Some(cert), Some(key)) = (&args.cert, &args.key) {
        if cert.exists() && key.exists() {
            log::info!("Loading TLS certificate from {:?} and {:?}", cert, key);
            match RustlsConfig::from_pem_file(cert, key).await {
                Ok(cfg) => return cfg,
                // Never crash-loop on a corrupt/half-renewed cert: fall back so the UI stays reachable
                Err(e) => log::error!("Failed to load TLS cert/key ({}); falling back to self-signed", e),
            }
        } else {
            log::warn!("Configured cert/key not found; falling back to temporary self-signed cert");
        }
    }
    self_signed_tls(&args.domain).await
}

async fn no_store(mut res: Response) -> Response {
    let h = res.headers_mut();
    // Tesla's browser caches aggressively; always serve the UI/API fresh after module updates,
    // while preserving explicit Cache-Control headers on cacheable routes like /api/km/icon/{pkg}.
    if !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    res
}

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let _aa_setup = android_auto::setup();

    let args = Args::parse();
    let mode = if args.mode.eq_ignore_ascii_case("apps") {
        "apps".to_string()
    } else {
        "aa".to_string()
    };
    let apps_bitrate_kbps = args.apps_bitrate.clamp(1000, 10000);
    let preset = VideoPreset::from_params(&args.resolution, args.fps, args.dpi);
    log::info!(
        "Starting tesla-aa-daemon v{} (mode={}, {}x{} @ {}fps, {}dpi, apps_bitrate={}kbps, audio_sinks={})",
        env!("CARGO_PKG_VERSION"),
        mode,
        preset.width,
        preset.height,
        preset.fps,
        preset.dpi,
        apps_bitrate_kbps,
        args.audio_sinks
    );

    let shared = SharedBridgeState::new_with_mode(
        preset.clone(),
        Some(args.viewport_file.clone()),
        args.screen_mode.clone(),
        args.night_mode,
        mode.clone(),
        apps_bitrate_kbps,
        args.left_hand,
    );

    if let Some(direct_handle) = shared.direct.clone() {
        let direct_cfg = DirectConfig {
            dex_path: args.display_server_dex.clone(),
            port: args.direct_port,
            fps: preset.fps,
            dpi: preset.dpi,
        };
        let direct_shared = shared.clone();
        tokio::spawn(async move {
            run_direct_connector(direct_cfg, direct_handle, direct_shared).await;
        });
    } else {
        let aa_shared = shared.clone();
        let aa_addr = args.aa_addr.clone();
        let audio_sinks = args.audio_sinks;
        let left_hand = args.left_hand;
        let hide_clock = args.hide_clock;
        tokio::spawn(async move {
            run_aa_connector(aa_addr, audio_sinks, left_hand, hide_clock, aa_shared).await;
        });
    }

    // Periodic 10s video telemetry roll-up (updates rolling rx_fps/rx_kbps; logs only when active).
    let stats_shared = shared.clone();
    let mut stats_exit = shared.exit_tx.subscribe();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(
            tokio::time::Instant::now() + VIDEO_STATS_INTERVAL,
            VIDEO_STATS_INTERVAL,
        );
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut prev = Window::default();
        let mut last_tick = Instant::now();
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let now = Instant::now();
                    let secs = now.duration_since(last_tick).as_secs_f64();
                    last_tick = now;
                    let clients = stats_shared.active_clients.load(Ordering::Relaxed);
                    if let Some(line) = stats_shared.video_stats.roll_window(&mut prev, secs, clients) {
                        log::info!("{}", line);
                    }
                }
                _ = stats_exit.wait_for(|c| c.is_some()) => break,
            }
        }
    });

    let app_state = AppState {
        bridge: shared.clone(),
        config_file: args.config_file.clone(),
        config_lock: Arc::new(Mutex::new(())),
        mode,
        apps_bitrate_kbps,
        resolution_name: args.resolution.clone(),
        audio_sinks: args.audio_sinks,
        left_hand: args.left_hand,
        hide_clock: args.hide_clock,
        screen_mode: args.screen_mode.clone(),
    };

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/ws", get(ws_handler))
        .route("/api/status", get(status_handler))
        .route("/api/config", get(get_config_handler).post(post_config_handler))
        .route("/api/reset-aa", post(reset_aa_handler))
        .route("/api/apps/installed", get(installed_apps_handler))
        .route("/api/km/apps", get(km_apps_handler))
        .route("/api/km/action", post(km_action_handler))
        .route("/api/km/icon/{pkg}", get(km_icon_handler))
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
        .layer(axum::middleware::map_response(no_store))
        .with_state(app_state);

    if !args.http_listen.is_empty() && args.http_listen != "none" {
        match args.http_listen.parse::<SocketAddr>() {
            Ok(http_addr) => {
                let http_app = app.clone();
                tokio::spawn(async move {
                    match tokio::net::TcpListener::bind(http_addr).await {
                        Ok(listener) => {
                            log::info!("HTTP server listening on http://{}", http_addr);
                            if let Err(e) = axum::serve(listener, http_app).await {
                                log::error!("HTTP server error: {}", e);
                            }
                        }
                        Err(e) => log::error!("Failed to bind HTTP {}: {}", http_addr, e),
                    }
                });
            }
            Err(e) => log::error!("Invalid --http-listen '{}': {}", args.http_listen, e),
        }
    }

    let tls_config = load_or_generate_tls(&args).await;
    let https_addr: SocketAddr = match args.https_listen.parse() {
        Ok(a) => a,
        Err(e) => {
            log::error!("Invalid --https-listen '{}': {}", args.https_listen, e);
            std::process::exit(2);
        }
    };

    // Graceful shutdown: request_exit() -> stop accepting, drain briefly, then exit(code).
    let handle = axum_server::Handle::new();
    let sd_handle = handle.clone();
    let mut exit_rx = shared.exit_tx.subscribe();
    tokio::spawn(async move {
        if exit_rx.wait_for(|c| c.is_some()).await.is_ok() {
            sd_handle.graceful_shutdown(Some(Duration::from_millis(400)));
        }
    });

    log::info!("HTTPS/WSS server listening on https://{} (TCP_NODELAY + bounded send queue)", https_addr);
    let tls_acceptor = RustlsAcceptor::new(tls_config).acceptor(LowLatencyAcceptor::new());
    let res = axum_server::bind(https_addr)
        .acceptor(tls_acceptor)
        .handle(handle)
        .serve(app.into_make_service())
        .await;

    let requested = *shared.exit_tx.borrow();
    match (res, requested) {
        (_, Some(code)) => {
            log::info!("HTTPS server stopped -> exit({})", code);
            std::process::exit(code);
        }
        (Err(e), None) => {
            log::error!("HTTPS server failed: {}", e);
            std::process::exit(1);
        }
        (Ok(()), None) => std::process::exit(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_parser_validates_bounds() {
        assert!(parse_touch(&[]).is_none());
        assert!(parse_touch(&[0x10, 0, 0, 0]).is_none()); // zero pointers
        assert!(parse_touch(&[0x10, 0, 0, 1, 0, 0]).is_none()); // truncated
        assert!(parse_touch(&[0x10, 0, 1, 1, 0, 0, 1, 0, 2]).is_none()); // idx >= count
        let (a, i, p) = parse_touch(&[0x10, 2, 0, 1, 3, 0x01, 0x02, 0x00, 0x10]).unwrap();
        assert_eq!((a, i), (2, 0));
        assert_eq!(p, vec![(3, 0x0102, 0x10)]);
    }

    #[test]
    fn env_round_trip_is_shell_safe() {
        let dir = std::env::temp_dir().join(format!("taa-test-{}", std::process::id()));
        let path = dir.join("config.env");
        let mut map = BTreeMap::new();
        map.insert("DOMAIN".to_string(), "a$(reboot)`x`\"b\\c\nd".to_string());
        map.insert("BAD KEY".to_string(), "x".to_string());
        write_env_map(&path, &map).unwrap();
        let txt = std::fs::read_to_string(&path).unwrap();
        assert!(txt.contains("DOMAIN=\"a(reboot)xbcd\""));
        assert!(!txt.contains("BAD KEY"));
        assert_eq!(read_env_map(&path).get("DOMAIN").unwrap(), "a(reboot)xbcd");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cli_args_match_ctl_invocation() {
        let args = Args::try_parse_from([
            "tesla-aa-daemon",
            "--aa-addr",
            "127.0.0.1:5277",
            "--https-listen",
            "0.0.0.0:8443",
            "--http-listen",
            "127.0.0.1:8080",
            "--domain",
            "aa.example.com",
            "--resolution",
            "1080p",
            "--fps",
            "60",
            "--dpi",
            "200",
            "--left-hand",
            "false",
            "--hide-clock",
            "true",
            "--screen-mode",
            "16_9",
            "--night-mode",
            "true",
            "--mode",
            "apps",
            "--apps-bitrate",
            "4000",
            "--cert",
            "/tmp/fullchain.pem",
            "--key",
            "/tmp/privkey.pem",
            "--audio-sinks",
        ])
        .expect("ctl.sh CLI flags must parse");
        assert_eq!(args.mode, "apps");
        assert_eq!(args.apps_bitrate, 4000);
        assert_eq!(args.resolution, "1080p");
        assert_eq!(args.fps, 60);
        assert_eq!(args.dpi, 200);
        assert!(!args.left_hand);
        assert!(args.hide_clock);
        assert_eq!(args.screen_mode, "16_9");
        assert!(args.night_mode);
        assert!(args.audio_sinks);
    }

    #[test]
    fn ws_and_km_action_payloads_deserialize() {
        assert!(matches!(
            serde_json::from_str::<ClientJsonCmd>(r#"{"type":"smart_home"}"#).unwrap(),
            ClientJsonCmd::SmartHome
        ));
        assert!(matches!(
            serde_json::from_str::<ClientJsonCmd>(r#"{"type":"smart_back"}"#).unwrap(),
            ClientJsonCmd::SmartBack
        ));
        assert!(matches!(
            serde_json::from_str::<ClientJsonCmd>(r#"{"type":"aa_home"}"#).unwrap(),
            ClientJsonCmd::AaHome
        ));
        let p: KmActionPayload = serde_json::from_str(
            r#"{"action":"close","task_id":47554,"package":"com.google.android.youtube"}"#,
        )
        .unwrap();
        assert_eq!(p.action, "close");
        assert_eq!(p.task_id, Some(47554));
        assert_eq!(p.package.as_deref(), Some("com.google.android.youtube"));
        assert!(p.component.is_none());

        let launch_p: KmActionPayload = serde_json::from_str(
            r#"{"action":"launch","component":"com.google.android.youtube/.HomeActivity"}"#,
        )
        .unwrap();
        assert_eq!(launch_p.action, "launch");
        assert_eq!(
            launch_p.component.as_deref(),
            Some("com.google.android.youtube/.HomeActivity")
        );

        let cfg_p: UiConfigPayload = serde_json::from_str(
            r#"{"mode":"apps","apps_bitrate_kbps":4000,"resolution":"720p","fps":30,"dpi":175,"audio_sinks":false}"#,
        )
        .unwrap();
        assert_eq!(cfg_p.mode, "apps");
        assert_eq!(cfg_p.apps_bitrate_kbps, 4000);

        let ws_pip = serde_json::from_str::<ClientJsonCmd>(
            r#"{"type":"move_pip","task_id":55,"x":120,"y":80,"w":320,"h":180,"final":true}"#,
        )
        .unwrap();
        assert!(matches!(
            ws_pip,
            ClientJsonCmd::MovePip {
                task_id: 55,
                x: 120,
                y: 80,
                w: 320,
                h: 180,
                r#final: true
            }
        ));

        let http_pip: KmActionPayload = serde_json::from_str(
            r#"{"action":"move_pip","task_id":55,"x":120,"y":80,"w":320,"h":180}"#,
        )
        .unwrap();
        assert_eq!(http_pip.action, "move_pip");
        assert_eq!(http_pip.task_id, Some(55));
        assert_eq!(
            (http_pip.x, http_pip.y, http_pip.w, http_pip.h),
            (Some(120), Some(80), Some(320), Some(180))
        );
    }

    #[tokio::test]
    async fn no_store_preserves_explicit_cache_control() {
        let default_res = no_store((StatusCode::OK, "ok").into_response()).await;
        assert_eq!(
            default_res.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(
            default_res.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );

        let icon_res = no_store(
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, HeaderValue::from_static("image/png")),
                    (
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("public, max-age=86400"),
                    ),
                ],
                vec![0u8; 4],
            )
                .into_response(),
        )
        .await;
        assert_eq!(
            icon_res.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=86400"
        );
        assert_eq!(
            icon_res.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
    }

    #[tokio::test]
    async fn low_latency_tcp_tuning_enables_nodelay() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client_fut = tokio::net::TcpStream::connect(addr);
        let (accept_res, client_res) = tokio::join!(listener.accept(), client_fut);
        let (server_stream, _) = accept_res.unwrap();
        let _client_stream = client_res.unwrap();

        let acceptor = LowLatencyAcceptor::new();
        let (tuned, svc) = acceptor.accept(server_stream, "svc").await.unwrap();
        assert_eq!(svc, "svc");
        assert!(tuned.nodelay().unwrap());
    }
}
