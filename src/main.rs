mod aa_bridge;
mod h264;

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::{Html, IntoResponse},
    routing::{get, post},
};
use axum_server::tls_rustls::RustlsConfig;
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::aa_bridge::{SharedBridgeState, VideoPreset, run_aa_connector};

const INDEX_HTML: &str = include_str!("../web/index.html");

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
}

#[derive(Clone)]
struct AppState {
    bridge: Arc<SharedBridgeState>,
    config_file: PathBuf,
    resolution_name: String,
    audio_sinks: bool,
    left_hand: bool,
    hide_clock: bool,
    screen_mode: String,
}

#[derive(Serialize)]
struct StatusResponse {
    aa_connected: bool,
    active_clients: u64,
    width: u16,
    height: u16,
    margin_w: u16,
    margin_h: u16,
    active_w: u16,
    active_h: u16,
    fps: u16,
    dpi: u16,
    frames_rx: u64,
    bytes_rx: u64,
    has_sps_pps: bool,
    night_mode: bool,
}

#[derive(Serialize, Deserialize)]
struct UiConfigPayload {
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

fn default_true() -> bool {
    true
}
fn default_screen_mode() -> String {
    "full".into()
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClientJsonCmd {
    #[serde(rename = "key")]
    Key { code: u32 },
    #[serde(rename = "night")]
    Night { enabled: bool },
    #[serde(rename = "keyframe")]
    Keyframe,
    #[serde(rename = "viewport")]
    Viewport { w: u16, h: u16 },
}

async fn index_handler() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn status_handler(State(app): State<AppState>) -> Json<StatusResponse> {
    let state = &app.bridge;
    let has_sps_pps = state.codec_cache.read().await.combined_pkt.is_some();
    let l = *state.layout.read().await;
    Json(StatusResponse {
        aa_connected: state.aa_connected.load(Ordering::Relaxed),
        active_clients: state.active_clients.load(Ordering::Relaxed),
        width: l.width,
        height: l.height,
        margin_w: l.margin_w,
        margin_h: l.margin_h,
        active_w: l.active_w,
        active_h: l.active_h,
        fps: state.preset.fps,
        dpi: state.preset.dpi,
        frames_rx: state.frames_rx.load(Ordering::Relaxed),
        bytes_rx: state.bytes_rx.load(Ordering::Relaxed),
        has_sps_pps,
        night_mode: state.night_mode.load(Ordering::Relaxed),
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
                let val = v.trim().trim_matches('"').to_string();
                map.insert(key, val);
            }
        }
    }
    map
}

fn write_env_map(path: &Path, map: &BTreeMap<String, String>) -> std::io::Result<()> {
    let mut out = String::from("# Tesla Android Auto (KSU) Configuration\n");
    for (k, v) in map {
        let safe_v: String = v
            .chars()
            .filter(|c| !matches!(c, '"' | '`' | '$' | '\\' | '\n' | '\r'))
            .collect();
        out.push_str(&format!("{}=\"{}\"\n", k, safe_v));
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, out)
}

async fn get_config_handler(State(app): State<AppState>) -> Json<UiConfigPayload> {
    let map = read_env_map(&app.config_file);
    let resolution = map
        .get("RESOLUTION")
        .cloned()
        .unwrap_or_else(|| app.resolution_name.clone());
    let fps = map
        .get("FPS")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(app.bridge.preset.fps);
    let dpi = map
        .get("DPI")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(app.bridge.preset.dpi);
    let audio_sinks = map
        .get("AUDIO_SINKS")
        .map(|s| s == "true" || s == "1")
        .unwrap_or(app.audio_sinks);
    let left_hand = map
        .get("LEFT_HAND")
        .map(|s| s != "false" && s != "0")
        .unwrap_or(app.left_hand);
    let hide_clock = map
        .get("HIDE_CLOCK")
        .map(|s| s == "true" || s == "1")
        .unwrap_or(app.hide_clock);
    let screen_mode = map
        .get("SCREEN_MODE")
        .cloned()
        .unwrap_or_else(|| app.screen_mode.clone());
    Json(UiConfigPayload {
        resolution,
        fps,
        dpi,
        audio_sinks,
        left_hand,
        hide_clock,
        screen_mode,
    })
}

async fn post_config_handler(
    State(app): State<AppState>,
    Json(payload): Json<UiConfigPayload>,
) -> Json<serde_json::Value> {
    let res = match payload.resolution.as_str() {
        "480p" | "720p" | "1080p" => payload.resolution.as_str(),
        _ => "1080p",
    };
    let fps = if payload.fps <= 30 { 30 } else { 60 };
    let dpi = payload.dpi.clamp(100, 320);
    let screen_mode = if payload.screen_mode == "16_9" {
        "16_9"
    } else {
        "full"
    };

    let mut map = read_env_map(&app.config_file);
    map.insert("RESOLUTION".into(), res.into());
    map.insert("FPS".into(), fps.to_string());
    map.insert("DPI".into(), dpi.to_string());
    map.insert(
        "AUDIO_SINKS".into(),
        if payload.audio_sinks { "true" } else { "false" }.into(),
    );
    map.insert(
        "LEFT_HAND".into(),
        if payload.left_hand { "true" } else { "false" }.into(),
    );
    map.insert(
        "HIDE_CLOCK".into(),
        if payload.hide_clock { "true" } else { "false" }.into(),
    );
    map.insert("SCREEN_MODE".into(), screen_mode.into());

    if let Err(e) = write_env_map(&app.config_file, &map) {
        log::error!("Failed to write {:?}: {}", app.config_file, e);
        return Json(serde_json::json!({ "ok": false, "error": e.to_string() }));
    }

    log::info!(
        "Config updated from Tesla browser UI: res={} fps={} dpi={} lhd={} clock_hide={} mode={} -> restarting daemon",
        res,
        fps,
        dpi,
        payload.left_hand,
        payload.hide_clock,
        screen_mode
    );

    // Give HTTP response 150ms to flush before exiting so ctl.sh supervisor restarts us cleanly
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(150)).await;
        std::process::exit(0);
    });

    Json(serde_json::json!({ "ok": true, "restarting": true }))
}

async fn reset_aa_handler() -> Json<serde_json::Value> {
    log::warn!("AA reset requested from Tesla browser UI -> exiting (42)");
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(150)).await;
        std::process::exit(42);
    });
    Json(serde_json::json!({ "ok": true, "resetting": true }))
}

async fn ws_handler(ws: WebSocketUpgrade, State(app): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, app.bridge, app.config_file))
}

async fn handle_ws(socket: WebSocket, state: Arc<SharedBridgeState>, config_file: PathBuf) {
    state.active_clients.fetch_add(1, Ordering::Relaxed);
    log::info!(
        "Tesla browser WS connected (active={})",
        state.active_clients.load(Ordering::Relaxed)
    );

    let (mut ws_tx, mut ws_rx) = socket.split();

    let mut video_rx = state.video_tx.subscribe();
    let mut cfg_rx = state.config_tx.subscribe();

    let cfg_json = state.config_json().await;
    if ws_tx.send(Message::Text(cfg_json.into())).await.is_err() {
        state.active_clients.fetch_sub(1, Ordering::Relaxed);
        return;
    }

    let (cfg_pkt, gop_snapshot, need_kf) = {
        let cache = state.codec_cache.read().await;
        let snap = if cache.gop_complete && !cache.gop_frames.is_empty() {
            cache.gop_frames.clone()
        } else if let Some(idr) = cache.gop_frames.first() {
            vec![idr.clone()]
        } else {
            Vec::new()
        };
        let need_kf = !cache.gop_complete || snap.is_empty();
        (cache.combined_pkt.clone(), snap, need_kf)
    };

    if let Some(pkt) = cfg_pkt {
        let _ = ws_tx.send(Message::Binary(pkt)).await;
    }
    let mut last_burst_ts: u64 = 0;
    for pkt in gop_snapshot {
        if pkt.len() >= 9 {
            last_burst_ts = u64::from_be_bytes(pkt[1..9].try_into().unwrap_or([0; 8]));
        }
        if ws_tx.send(Message::Binary(pkt)).await.is_err() {
            state.active_clients.fetch_sub(1, Ordering::Relaxed);
            return;
        }
    }
    if need_kf {
        let kf_state = state.clone();
        tokio::spawn(async move {
            kf_state.request_keyframe().await;
        });
    }

    let send_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                res = video_rx.recv() => {
                    match res {
                        Ok(pkt) => {
                            if last_burst_ts > 0 && pkt.len() >= 9 && pkt[0] == 0x03 {
                                let ts = u64::from_be_bytes(pkt[1..9].try_into().unwrap_or([0; 8]));
                                if ts <= last_burst_ts {
                                    continue;
                                }
                                last_burst_ts = 0;
                            }
                            if ws_tx.send(Message::Binary(pkt)).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            log::debug!("WS client lagged by {} frames", skipped);
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                res = cfg_rx.recv() => {
                    if let Ok(cfg_msg) = res {
                        if ws_tx.send(Message::Text(cfg_msg.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });

    let recv_state = state.clone();
    let recv_cfg_file = config_file.clone();
    let recv_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_rx.next().await {
            match msg {
                Message::Binary(data) => {
                    if data.len() >= 4 && data[0] == 0x10 {
                        let action = data[1];
                        let action_idx = data[2] as u32;
                        let count = data[3] as usize;
                        if data.len() >= 4 + count * 5 {
                            let mut pts = Vec::with_capacity(count);
                            let mut off = 4;
                            for _ in 0..count {
                                let id = data[off] as u32;
                                let x = u16::from_be_bytes([data[off + 1], data[off + 2]]) as u32;
                                let y = u16::from_be_bytes([data[off + 3], data[off + 4]]) as u32;
                                pts.push((id, x, y));
                                off += 5;
                            }
                            recv_state.send_touch(action, action_idx, &pts).await;
                        }
                    }
                }
                Message::Text(txt) => {
                    if let Ok(cmd) = serde_json::from_str::<ClientJsonCmd>(&txt) {
                        match cmd {
                            ClientJsonCmd::Key { code } => recv_state.send_keycode(code).await,
                            ClientJsonCmd::Night { enabled } => {
                                recv_state.set_night_mode(enabled).await;
                                let mut map = read_env_map(&recv_cfg_file);
                                map.insert(
                                    "NIGHT_MODE".into(),
                                    if enabled { "true" } else { "false" }.into(),
                                );
                                if let Err(e) = write_env_map(&recv_cfg_file, &map) {
                                    log::warn!("Failed to persist NIGHT_MODE: {}", e);
                                }
                            }
                            ClientJsonCmd::Keyframe => recv_state.request_keyframe().await,
                            ClientJsonCmd::Viewport { w, h } => {
                                recv_state.update_viewport(w, h).await;
                            }
                        }
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    tokio::select! {
        _ = send_task => {},
        _ = recv_task => {},
    }

    state.active_clients.fetch_sub(1, Ordering::Relaxed);
    log::info!(
        "Tesla browser WS disconnected (active={})",
        state.active_clients.load(Ordering::Relaxed)
    );
}

async fn load_or_generate_tls(args: &Args) -> RustlsConfig {
    if let (Some(cert), Some(key)) = (&args.cert, &args.key) {
        if cert.exists() && key.exists() {
            log::info!("Loading TLS certificate from {:?} and {:?}", cert, key);
            return RustlsConfig::from_pem_file(cert, key)
                .await
                .expect("Failed to load TLS cert/key PEM files");
        }
        log::warn!("Configured cert/key not found; falling back to temporary self-signed cert");
    }

    log::warn!(
        "Generating temporary self-signed TLS cert for '{}' (local testing only)",
        args.domain
    );
    let certified = rcgen::generate_simple_self_signed(vec![
        args.domain.clone(),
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

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let _aa_setup = android_auto::setup();

    let args = Args::parse();
    let preset = VideoPreset::from_params(&args.resolution, args.fps, args.dpi);
    log::info!(
        "Starting tesla-aa-daemon ({}x{} @ {}fps, {}dpi, audio_sinks={})",
        preset.width,
        preset.height,
        preset.fps,
        preset.dpi,
        args.audio_sinks
    );

    let shared = SharedBridgeState::new(
        preset,
        Some(args.viewport_file.clone()),
        args.screen_mode.clone(),
        args.night_mode,
    );

    let aa_shared = shared.clone();
    let aa_addr = args.aa_addr.clone();
    let audio_sinks = args.audio_sinks;
    let left_hand = args.left_hand;
    let hide_clock = args.hide_clock;
    tokio::spawn(async move {
        run_aa_connector(aa_addr, audio_sinks, left_hand, hide_clock, aa_shared).await;
    });

    let app_state = AppState {
        bridge: shared,
        config_file: args.config_file.clone(),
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
        .with_state(app_state);

    if !args.http_listen.is_empty() && args.http_listen != "none" {
        let http_addr: SocketAddr = args
            .http_listen
            .parse()
            .expect("Invalid --http-listen address");
        let http_app = app.clone();
        tokio::spawn(async move {
            log::info!("HTTP server listening on http://{}", http_addr);
            if let Ok(listener) = tokio::net::TcpListener::bind(http_addr).await {
                let _ = axum::serve(listener, http_app).await;
            }
        });
    }

    let tls_config = load_or_generate_tls(&args).await;
    let https_addr: SocketAddr = args
        .https_listen
        .parse()
        .expect("Invalid --https-listen address");
    log::info!("HTTPS/WSS server listening on https://{}", https_addr);
    axum_server::bind_rustls(https_addr, tls_config)
        .serve(app.into_make_service())
        .await
        .expect("HTTPS server failed");
}
