//! Direct Root "Apps Mode" backend: supervises `VirtualDisplayServer.dex` via `app_process64`,
//! streams hardware H.264 frames into [`SharedBridgeState`]'s existing WebCodecs/GOP pipeline,
//! and bridges multi-touch, keycodes, instant IDR sync, idle suspend, and app/task control over
//! a low-latency local TCP socket (`127.0.0.1:5278`).

use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::Command,
    sync::{Mutex, RwLock, mpsc, oneshot},
};

use crate::aa_bridge::{
    KmActionError, KmAppInfo, KmState, SharedBridgeState, TaskBounds, is_protected_package,
    is_valid_component,
};
use crate::video_stats::epoch_ms;

pub const DEFAULT_DISPLAY_SERVER_DEX: &str =
    "/data/adb/modules/tesla_aa_ksu/bin/VirtualDisplayServer.dex";
pub const DEFAULT_DIRECT_PORT: u16 = 5278;

// Server -> Daemon frame kinds
pub const SRV_PKT_CONFIG: u8 = 0x01;
pub const SRV_PKT_KEYFRAME: u8 = 0x02;
pub const SRV_PKT_DELTA: u8 = 0x03;
pub const SRV_PKT_JSON: u8 = 0x20;

// Daemon -> Server command kinds
pub const CMD_TOUCH: u8 = 0x10;
pub const CMD_KEY: u8 = 0x11;
pub const CMD_SYNC_FRAME: u8 = 0x12;
pub const CMD_SUSPEND: u8 = 0x13;
pub const CMD_BITRATE: u8 = 0x14;
pub const CMD_JSON: u8 = 0x15;

/// Safety bound on incoming server frame payloads (8 MiB).
const MAX_SERVER_FRAME_LEN: usize = 8 * 1024 * 1024;
/// Tiny debounce on instant IDR requests so simultaneous browser lag triggers coalesce cleanly.
const DIRECT_KF_DEBOUNCE_MS: u64 = 80;
/// RPC timeout for fast display control actions.
const RPC_TIMEOUT: Duration = Duration::from_millis(3500);
/// RPC timeout for PackageManager installed-app enumeration.
const INSTALLED_RPC_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledApp {
    pub package: String,
    pub component: String,
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct DirectConfig {
    pub dex_path: PathBuf,
    pub port: u16,
    pub fps: u16,
    pub dpi: u16,
}

/// Clamp and even-align a landscape Tesla viewport for direct VirtualDisplay / c2.qti.avc.encoder.
/// Falls back to `968x704` when input is portrait or below minimum safe bounds.
pub fn align_direct_viewport(vw: u16, vh: u16) -> (u16, u16) {
    if vw < 480 || vh < 320 || vw <= vh {
        return (968, 704);
    }
    let w = vw.clamp(480, 1920) & !1;
    let h = vh.clamp(320, 1200) & !1;
    (w, h)
}

/// Encode a Daemon -> VirtualDisplayServer command frame: `[kind: u8, len: u32 BE, payload]`.
pub fn encode_cmd_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Encode multi-touch pointers for `CMD_TOUCH` payload:
/// `[action: u8, action_idx: u8, count: u8, (id: u8, x: u16 BE, y: u16 BE)*]`.
pub fn encode_touch_payload(
    action: u8,
    action_idx: u32,
    pointers: &[(u32, u32, u32)],
    active_w: u16,
    active_h: u16,
) -> Option<Vec<u8>> {
    let count = pointers.len();
    if count == 0 || count > 10 || action_idx as usize >= count {
        return None;
    }
    let max_x = active_w.saturating_sub(1) as u32;
    let max_y = active_h.saturating_sub(1) as u32;
    let mut out = Vec::with_capacity(3 + count * 5);
    out.push(action);
    out.push(action_idx as u8);
    out.push(count as u8);
    for &(id, x, y) in pointers {
        out.push(id as u8);
        out.extend_from_slice(&(x.min(max_x) as u16).to_be_bytes());
        out.extend_from_slice(&(y.min(max_y) as u16).to_be_bytes());
    }
    Some(out)
}

/// Read one Server -> Daemon frame: `[kind: u8, ts_us: u64 BE, len: u32 BE, payload: len]`.
pub async fn read_server_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<(u8, u64, Vec<u8>)> {
    let mut hdr = [0u8; 13];
    reader.read_exact(&mut hdr).await?;
    let kind = hdr[0];
    let ts_us = u64::from_be_bytes([
        hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7], hdr[8],
    ]);
    let len = u32::from_be_bytes([hdr[9], hdr[10], hdr[11], hdr[12]]) as usize;
    if len > MAX_SERVER_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Server frame length {} exceeds max {}", len, MAX_SERVER_FRAME_LEN),
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    Ok((kind, ts_us, payload))
}

/// Minimum allowed width/height (in VirtualDisplay pixels) for a PiP window move/resize request.
pub const MIN_PIP_DIM: i32 = 120;

/// Validate and clamp a PiP window rectangle inside `(0..disp_w, 0..disp_h)`.
/// Rejects sizes smaller than `120x120` (returns `None`).
pub fn clamp_pip_bounds(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    disp_w: u16,
    disp_h: u16,
) -> Option<TaskBounds> {
    let dw = disp_w as i32;
    let dh = disp_h as i32;
    if w < MIN_PIP_DIM || h < MIN_PIP_DIM || dw < MIN_PIP_DIM || dh < MIN_PIP_DIM {
        return None;
    }
    let cw = w.clamp(MIN_PIP_DIM, dw);
    let ch = h.clamp(MIN_PIP_DIM, dh);
    let cx = x.clamp(0, (dw - cw).max(0));
    let cy = y.clamp(0, (dh - ch).max(0));
    Some(TaskBounds {
        x: cx,
        y: cy,
        w: cw,
        h: ch,
    })
}

/// Parse an optional JSON `"bounds": {"x":..,"y":..,"w":..,"h":..}` object into [`TaskBounds`].
pub fn parse_task_bounds(val: Option<&Value>) -> Option<TaskBounds> {
    let obj = val?.as_object()?;
    let x = obj.get("x")?.as_i64()?.try_into().ok()?;
    let y = obj.get("y")?.as_i64()?.try_into().ok()?;
    let w: i32 = obj.get("w")?.as_i64()?.try_into().ok()?;
    let h: i32 = obj.get("h")?.as_i64()?.try_into().ok()?;
    if w <= 0 || h <= 0 {
        return None;
    }
    Some(TaskBounds { x, y, w, h })
}

/// Parse an array of task objects from VirtualDisplayServer JSON into [`KmAppInfo`] items.
pub fn parse_direct_tasks_json(val: &Value) -> Vec<KmAppInfo> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(task_id) = item.get("task_id").and_then(|v| v.as_u64()).map(|v| v as u32) else {
            continue;
        };
        let Some(package) = item.get("package").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(component) = item.get("component").and_then(|v| v.as_str()) else {
            continue;
        };
        if !is_valid_component(component) || is_protected_package(package) {
            continue;
        }
        let label = item
            .get("label")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(package)
            .to_string();
        let mode = item
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("fullscreen")
            .to_string();
        let visible = item.get("visible").and_then(|v| v.as_bool()).unwrap_or(false);
        let focused = item.get("focused").and_then(|v| v.as_bool()).unwrap_or(false);
        let bounds = parse_task_bounds(item.get("bounds"));
        out.push(KmAppInfo {
            task_id,
            package: package.to_string(),
            component: component.to_string(),
            label,
            mode,
            visible,
            focused,
            bounds,
        });
    }
    out
}

/// Parse installed launcher apps array from VirtualDisplayServer JSON.
pub fn parse_installed_apps_json(val: &Value) -> Vec<InstalledApp> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(package) = item.get("package").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(component) = item.get("component").and_then(|v| v.as_str()) else {
            continue;
        };
        if !is_valid_component(component) {
            continue;
        }
        let label = item
            .get("label")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(package)
            .to_string();
        out.push(InstalledApp {
            package: package.to_string(),
            component: component.to_string(),
            label,
        });
    }
    out
}

pub struct DirectBridgeHandle {
    tx: RwLock<Option<mpsc::Sender<Vec<u8>>>>,
    pending_rpc: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    rpc_seq: AtomicU64,
    last_kf_ms: AtomicU64,
    pub display_id: AtomicU32,
    pub bitrate_kbps: AtomicU32,
    pub launcher_visible: AtomicBool,
    pub tasks_cache: RwLock<KmState>,
    pub installed_cache: RwLock<Vec<InstalledApp>>,
}

impl DirectBridgeHandle {
    pub fn new(bitrate_kbps: u32) -> Arc<Self> {
        Arc::new(Self {
            tx: RwLock::new(None),
            pending_rpc: Mutex::new(HashMap::new()),
            rpc_seq: AtomicU64::new(1),
            last_kf_ms: AtomicU64::new(0),
            display_id: AtomicU32::new(0),
            bitrate_kbps: AtomicU32::new(bitrate_kbps.clamp(1000, 10000)),
            launcher_visible: AtomicBool::new(true),
            tasks_cache: RwLock::new(KmState::default()),
            installed_cache: RwLock::new(Vec::new()),
        })
    }

    async fn send_raw(&self, frame: Vec<u8>) -> bool {
        let tx = { self.tx.read().await.clone() };
        match tx {
            Some(ch) => ch.try_send(frame).is_ok(),
            None => false,
        }
    }

    pub async fn send_touch(
        &self,
        action: u8,
        action_idx: u32,
        pointers: &[(u32, u32, u32)],
        active_w: u16,
        active_h: u16,
    ) {
        if let Some(payload) = encode_touch_payload(action, action_idx, pointers, active_w, active_h)
        {
            self.send_raw(encode_cmd_frame(CMD_TOUCH, &payload)).await;
        }
    }

    pub async fn send_key(&self, code: u32) {
        self.send_raw(encode_cmd_frame(CMD_KEY, &code.to_be_bytes()))
            .await;
    }

    /// Request an instant hardware IDR sync frame (<50ms via MediaCodec `request-sync`).
    pub async fn request_keyframe(&self) -> bool {
        let now = epoch_ms();
        let prev = self.last_kf_ms.load(Ordering::Acquire);
        if now.saturating_sub(prev) < DIRECT_KF_DEBOUNCE_MS {
            return false;
        }
        if self
            .last_kf_ms
            .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        self.send_raw(encode_cmd_frame(CMD_SYNC_FRAME, &[])).await
    }

    pub async fn set_suspended(&self, paused: bool) {
        let byte = if paused { 1u8 } else { 0u8 };
        self.send_raw(encode_cmd_frame(CMD_SUSPEND, &[byte])).await;
    }

    pub async fn set_bitrate(&self, kbps: u32) {
        let clamped = kbps.clamp(1000, 10000);
        self.bitrate_kbps.store(clamped, Ordering::Relaxed);
        let bps = clamped.saturating_mul(1000);
        self.send_raw(encode_cmd_frame(CMD_BITRATE, &bps.to_be_bytes()))
            .await;
    }

    pub async fn send_shutdown(&self) {
        let id = self.rpc_seq.fetch_add(1, Ordering::Relaxed);
        let payload = json!({ "id": id, "cmd": "shutdown" }).to_string();
        let _ = self
            .send_raw(encode_cmd_frame(CMD_JSON, payload.as_bytes()))
            .await;
    }

    async fn call_rpc(&self, mut req: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.rpc_seq.fetch_add(1, Ordering::Relaxed);
        if let Some(obj) = req.as_object_mut() {
            obj.insert("id".into(), json!(id));
        }
        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut map = self.pending_rpc.lock().await;
            map.insert(id, resp_tx);
        }
        let payload = req.to_string();
        if !self
            .send_raw(encode_cmd_frame(CMD_JSON, payload.as_bytes()))
            .await
        {
            self.pending_rpc.lock().await.remove(&id);
            return Err("Direct Apps display server is not connected".into());
        }
        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(_)) => Err("Direct Apps display server disconnected during request".into()),
            Err(_) => {
                self.pending_rpc.lock().await.remove(&id);
                Err("Direct Apps request timed out".into())
            }
        }
    }

    pub async fn list_tasks(&self) -> KmState {
        match self.call_rpc(json!({ "cmd": "list_tasks" }), RPC_TIMEOUT).await {
            Ok(v) if v.get("ok").and_then(|b| b.as_bool()) == Some(true) => {
                let disp_id = v
                    .get("display_id")
                    .and_then(|d| d.as_u64())
                    .map(|d| d as u32)
                    .or_else(|| {
                        let d = self.display_id.load(Ordering::Relaxed);
                        (d > 0).then_some(d)
                    });
                let apps = v
                    .get("apps")
                    .map(parse_direct_tasks_json)
                    .unwrap_or_default();
                let st = KmState {
                    active: disp_id.is_some(),
                    display_id: disp_id,
                    home_task_id: None,
                    apps,
                };
                *self.tasks_cache.write().await = st.clone();
                st
            }
            _ => self.tasks_cache.read().await.clone(),
        }
    }

    pub async fn list_installed(&self, force: bool) -> Result<Vec<InstalledApp>, String> {
        if !force {
            let cached = self.installed_cache.read().await;
            if !cached.is_empty() {
                return Ok(cached.clone());
            }
        }
        let resp = self
            .call_rpc(
                json!({ "cmd": "list_installed", "force": force }),
                INSTALLED_RPC_TIMEOUT,
            )
            .await?;
        if resp.get("ok").and_then(|b| b.as_bool()) != Some(true) {
            let err = resp
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("Failed to query installed apps");
            return Err(err.to_string());
        }
        let apps = resp
            .get("apps")
            .map(parse_installed_apps_json)
            .unwrap_or_default();
        *self.installed_cache.write().await = apps.clone();
        Ok(apps)
    }

    pub async fn launch_app(&self, component: &str) -> Result<(), KmActionError> {
        if !is_valid_component(component) {
            return Err(KmActionError::BadRequest(format!(
                "Invalid component '{}'",
                component
            )));
        }
        let resp = self
            .call_rpc(
                json!({ "cmd": "launch", "component": component }),
                RPC_TIMEOUT,
            )
            .await
            .map_err(KmActionError::Failed)?;
        if resp.get("ok").and_then(|b| b.as_bool()) == Some(true) {
            self.launcher_visible.store(false, Ordering::Relaxed);
            Ok(())
        } else {
            let msg = resp
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("Failed to launch app");
            Err(KmActionError::Failed(msg.to_string()))
        }
    }

    pub async fn focus_task(
        &self,
        component: Option<&str>,
        task_id: Option<u32>,
    ) -> Result<(), KmActionError> {
        if let Some(c) = component {
            if !is_valid_component(c) {
                return Err(KmActionError::BadRequest(format!(
                    "Invalid component '{}'",
                    c
                )));
            }
        }
        if component.is_none() && task_id.is_none() {
            return Err(KmActionError::BadRequest(
                "Missing component or task_id".into(),
            ));
        }
        let mut req = json!({ "cmd": "focus" });
        if let Some(obj) = req.as_object_mut() {
            if let Some(c) = component {
                obj.insert("component".into(), json!(c));
            }
            if let Some(tid) = task_id {
                obj.insert("task_id".into(), json!(tid));
            }
        }
        let resp = self
            .call_rpc(req, RPC_TIMEOUT)
            .await
            .map_err(KmActionError::Failed)?;
        if resp.get("ok").and_then(|b| b.as_bool()) == Some(true) {
            self.launcher_visible.store(false, Ordering::Relaxed);
            Ok(())
        } else {
            let msg = resp
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("Failed to focus app");
            Err(KmActionError::Failed(msg.to_string()))
        }
    }

    pub async fn minimize(&self, task_id: Option<u32>) -> Result<(), KmActionError> {
        let mut is_floating_target = false;
        let mut other_visible_non_pip = false;
        if let Some(tid) = task_id {
            let cache = self.tasks_cache.read().await;
            for app in &cache.apps {
                if app.task_id == tid {
                    if is_protected_package(&app.package) {
                        return Err(KmActionError::Forbidden(
                            "Refusing to minimize protected package".into(),
                        ));
                    }
                    is_floating_target = matches!(app.mode.as_str(), "pinned" | "freeform");
                } else if app.visible && !matches!(app.mode.as_str(), "pinned" | "freeform") {
                    other_visible_non_pip = true;
                }
            }
        }
        if !is_floating_target || !other_visible_non_pip {
            self.launcher_visible.store(true, Ordering::Relaxed);
        }
        let req = match task_id {
            Some(tid) => json!({ "cmd": "minimize", "task_id": tid }),
            None => json!({ "cmd": "minimize" }),
        };
        let resp = self
            .call_rpc(req, RPC_TIMEOUT)
            .await
            .map_err(KmActionError::Failed)?;
        if resp.get("ok").and_then(|b| b.as_bool()) == Some(false) {
            let msg = resp
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("Failed to minimize task");
            return Err(KmActionError::Failed(msg.to_string()));
        }
        Ok(())
    }

    async fn ensure_movable_task(&self, task_id: u32) -> Result<(), KmActionError> {
        if task_id == 0 {
            return Err(KmActionError::BadRequest("Invalid task_id".into()));
        }
        let cache = self.tasks_cache.read().await;
        if let Some(app) = cache.apps.iter().find(|a| a.task_id == task_id) {
            if is_protected_package(&app.package) {
                return Err(KmActionError::Forbidden(
                    "Refusing to move protected package".into(),
                ));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn move_pip(
        &self,
        task_id: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        disp_w: u16,
        disp_h: u16,
        is_final: bool,
    ) -> Result<TaskBounds, KmActionError> {
        self.ensure_movable_task(task_id).await?;
        let clamped = clamp_pip_bounds(x, y, w, h, disp_w, disp_h).ok_or_else(|| {
            KmActionError::BadRequest("Invalid PiP bounds (min 120x120)".into())
        })?;
        let resp = self
            .call_rpc(
                json!({
                    "cmd": "move_pip",
                    "task_id": task_id,
                    "x": clamped.x,
                    "y": clamped.y,
                    "w": clamped.w,
                    "h": clamped.h,
                    "final": is_final,
                }),
                RPC_TIMEOUT,
            )
            .await
            .map_err(KmActionError::Failed)?;
        if resp.get("ok").and_then(|b| b.as_bool()) == Some(true) {
            Ok(parse_task_bounds(resp.get("bounds")).unwrap_or(clamped))
        } else {
            let msg = resp
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("Failed to move PiP task");
            Err(KmActionError::Failed(msg.to_string()))
        }
    }

    /// Low-latency fire-and-forget PiP drag frame (used by WS while actively dragging).
    #[allow(clippy::too_many_arguments)]
    pub async fn move_pip_fast(
        &self,
        task_id: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        disp_w: u16,
        disp_h: u16,
        is_final: bool,
    ) {
        if self.ensure_movable_task(task_id).await.is_err() {
            return;
        }
        let Some(clamped) = clamp_pip_bounds(x, y, w, h, disp_w, disp_h) else {
            return;
        };
        let payload = json!({
            "id": 0,
            "cmd": "move_pip",
            "task_id": task_id,
            "x": clamped.x,
            "y": clamped.y,
            "w": clamped.w,
            "h": clamped.h,
            "final": is_final,
        })
        .to_string();
        let _ = self
            .send_raw(encode_cmd_frame(CMD_JSON, payload.as_bytes()))
            .await;
    }

    pub async fn close_task(
        &self,
        task_id: Option<u32>,
        package: Option<&str>,
        component: Option<&str>,
    ) -> Result<(), KmActionError> {
        if package.is_some_and(is_protected_package)
            || component
                .and_then(|c| c.split_once('/').map(|(p, _)| p))
                .is_some_and(is_protected_package)
        {
            return Err(KmActionError::Forbidden(
                "Refusing to close protected package".into(),
            ));
        }
        let tid = task_id.ok_or_else(|| KmActionError::BadRequest("Missing task_id".into()))?;
        let resp = self
            .call_rpc(json!({ "cmd": "close", "task_id": tid }), RPC_TIMEOUT)
            .await
            .map_err(KmActionError::Failed)?;
        if resp.get("ok").and_then(|b| b.as_bool()) == Some(true) {
            let st = self.list_tasks().await;
            if st.apps.is_empty() {
                self.launcher_visible.store(true, Ordering::Relaxed);
            }
            Ok(())
        } else {
            let msg = resp
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("Failed to close task");
            Err(KmActionError::Failed(msg.to_string()))
        }
    }

    async fn handle_server_json(&self, raw: &[u8], shared: &SharedBridgeState) {
        let Ok(val) = serde_json::from_slice::<Value>(raw) else {
            log::warn!("Ignoring malformed JSON from VirtualDisplayServer");
            return;
        };
        if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
            if id > 0 {
                let tx = self.pending_rpc.lock().await.remove(&id);
                if let Some(tx) = tx {
                    let _ = tx.send(val);
                    return;
                }
            }
        }
        if let Some(ev) = val.get("event").and_then(|v| v.as_str()) {
            match ev {
                "ready" => {
                    let disp = val
                        .get("display_id")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    let srv_w = val.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                    let srv_h = val.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                    if srv_w >= 480 && srv_h >= 320 {
                        let mut layout = shared.layout.write().await;
                        if layout.active_w != srv_w || layout.active_h != srv_h {
                            layout.width = srv_w;
                            layout.height = srv_h;
                            layout.active_w = srv_w;
                            layout.active_h = srv_h;
                            layout.margin_w = 0;
                            layout.margin_h = 0;
                        }
                    }
                    self.display_id.store(disp, Ordering::Relaxed);
                    {
                        let mut cache = self.tasks_cache.write().await;
                        cache.active = disp > 0;
                        cache.display_id = (disp > 0).then_some(disp);
                    }
                    log::info!(
                        "Direct Apps display server ready (display_id={}, {}x{} @{}fps, {}kbps, codec={})",
                        disp,
                        val.get("width").and_then(|v| v.as_u64()).unwrap_or(0),
                        val.get("height").and_then(|v| v.as_u64()).unwrap_or(0),
                        val.get("fps").and_then(|v| v.as_u64()).unwrap_or(0),
                        val.get("bitrate").and_then(|v| v.as_u64()).unwrap_or(0) / 1000,
                        val.get("codec").and_then(|v| v.as_str()).unwrap_or("unknown")
                    );
                }
                "tasks" => {
                    let disp = val
                        .get("display_id")
                        .and_then(|v| v.as_u64())
                        .map(|d| d as u32)
                        .or_else(|| {
                            let d = self.display_id.load(Ordering::Relaxed);
                            (d > 0).then_some(d)
                        });
                    let apps = val
                        .get("apps")
                        .map(parse_direct_tasks_json)
                        .unwrap_or_default();
                    let no_visible = apps.is_empty() || !apps.iter().any(|a| a.visible);
                    if no_visible {
                        self.launcher_visible.store(true, Ordering::Relaxed);
                    }
                    let state = KmState {
                        active: disp.is_some(),
                        display_id: disp,
                        home_task_id: None,
                        apps,
                    };
                    *self.tasks_cache.write().await = state.clone();
                    let msg = json!({
                        "type": "apps_update",
                        "state": state,
                        "launcherVisible": self.launcher_visible.load(Ordering::Relaxed),
                    })
                    .to_string();
                    let _ = shared.config_tx.send(msg);
                }
                "pip_bounds" => {
                    if let (Some(tid), Some(bounds)) = (
                        val.get("task_id").and_then(|v| v.as_u64()).map(|v| v as u32),
                        parse_task_bounds(val.get("bounds")),
                    ) {
                        let mode = val
                            .get("mode")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        {
                            let mut cache = self.tasks_cache.write().await;
                            if let Some(app) = cache.apps.iter_mut().find(|a| a.task_id == tid) {
                                app.bounds = Some(bounds);
                                if let Some(ref m) = mode {
                                    app.mode = m.clone();
                                }
                            }
                        }
                        let msg = json!({
                            "type": "pip_bounds",
                            "task_id": tid,
                            "ok": val.get("ok").and_then(|v| v.as_bool()).unwrap_or(true),
                            "mode": mode,
                            "bounds": bounds,
                        })
                        .to_string();
                        let _ = shared.config_tx.send(msg);
                    }
                }
                _ => {}
            }
        }
    }

    async fn clear_connection(&self) {
        *self.tx.write().await = None;
        self.display_id.store(0, Ordering::Relaxed);
        {
            let mut pending = self.pending_rpc.lock().await;
            pending.clear();
        }
        {
            let mut cache = self.tasks_cache.write().await;
            cache.active = false;
            cache.display_id = None;
            cache.apps.clear();
        }
    }
}

/// Supervise `VirtualDisplayServer.dex` and bridge its H.264/JSON/control stream into `shared`.
pub async fn run_direct_connector(
    cfg: DirectConfig,
    handle: Arc<DirectBridgeHandle>,
    shared: Arc<SharedBridgeState>,
) {
    let mut backoff_ms: u64 = 500;
    let mut exit_rx = shared.exit_tx.subscribe();

    loop {
        if shared.exit_requested.load(Ordering::Relaxed) {
            return;
        }
        let layout = *shared.layout.read().await;
        let (w, h) = align_direct_viewport(layout.active_w, layout.active_h);
        let bitrate_bps = handle.bitrate_kbps.load(Ordering::Relaxed).saturating_mul(1000);

        if !cfg.dex_path.exists() {
            log::error!(
                "VirtualDisplayServer.dex not found at {:?} — retrying in 3s",
                cfg.dex_path
            );
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(3)) => continue,
                _ = exit_rx.wait_for(|c| c.is_some()) => return,
            }
        }

        let cp = format!("-Djava.class.path={}", cfg.dex_path.to_string_lossy());
        let port_s = cfg.port.to_string();
        let w_s = w.to_string();
        let h_s = h.to_string();
        let fps_s = cfg.fps.to_string();
        let br_s = bitrate_bps.to_string();
        let dpi_s = cfg.dpi.to_string();

        log::info!(
            "Spawning Direct Apps VirtualDisplayServer ({}x{} @{}fps, {}kbps, {}dpi, port {})",
            w,
            h,
            cfg.fps,
            bitrate_bps / 1000,
            cfg.dpi,
            cfg.port
        );

        let mut child = match Command::new("app_process64")
            .args([
                cp.as_str(),
                "/",
                "VirtualDisplayServer",
                "--port",
                &port_s,
                "--width",
                &w_s,
                "--height",
                &h_s,
                "--fps",
                &fps_s,
                "--bitrate",
                &br_s,
                "--dpi",
                &dpi_s,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                log::error!("Failed to spawn app_process64 VirtualDisplayServer: {}", e);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    _ = exit_rx.wait_for(|c| c.is_some()) => return,
                }
                backoff_ms = (backoff_ms * 2).min(4000);
                continue;
            }
        };

        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    log::info!("[vd-server] {}", line);
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    log::info!("[vd-server] {}", line);
                }
            });
        }

        // Wait up to 6s for VirtualDisplayServer to bind 127.0.0.1:<port>
        let addr = format!("127.0.0.1:{}", cfg.port);
        let mut connected_stream: Option<TcpStream> = None;
        for _ in 0..50 {
            if shared.exit_requested.load(Ordering::Relaxed) {
                let _ = child.kill().await;
                return;
            }
            if let Ok(Some(status)) = child.try_wait() {
                log::warn!("VirtualDisplayServer exited early ({}) before TCP connect", status);
                break;
            }
            match TcpStream::connect(&addr).await {
                Ok(s) => {
                    let _ = s.set_nodelay(true);
                    connected_stream = Some(s);
                    break;
                }
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
            }
        }

        let Some(stream) = connected_stream else {
            log::error!("Timed out connecting to VirtualDisplayServer at {}", addr);
            let _ = child.kill().await;
            let _ = child.wait().await;
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                _ = exit_rx.wait_for(|c| c.is_some()) => return,
            }
            backoff_ms = (backoff_ms * 2).min(4000);
            continue;
        };

        backoff_ms = 500;
        let (mut rd, mut wr) = stream.into_split();
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<Vec<u8>>(256);
        *handle.tx.write().await = Some(cmd_tx);

        shared.aa_connected.store(true, Ordering::Relaxed);
        shared.video_ready.store(true, Ordering::Relaxed);
        shared.video_paused.store(false, Ordering::Relaxed);
        let _ = shared.config_tx.send(shared.config_json().await);

        // Pre-warm installed apps cache in the background so launcher opens instantly.
        let warm_handle = handle.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            match warm_handle.list_installed(false).await {
                Ok(list) => log::info!("Cached {} installed launcher apps for Direct Apps Mode", list.len()),
                Err(e) => log::warn!("Initial installed apps prefetch failed: {}", e),
            }
        });

        // If no browser is open yet (e.g. BT auto-start), pause encoder after brief warmup.
        if shared.active_clients.load(Ordering::Relaxed) == 0 {
            shared.schedule_idle_pause_after(Duration::from_secs(6));
        }

        let writer_task = tokio::spawn(async move {
            while let Some(frame) = cmd_rx.recv().await {
                if wr.write_all(&frame).await.is_err() {
                    break;
                }
            }
            let _ = wr.shutdown().await;
        });

        let rd_handle = handle.clone();
        let rd_shared = shared.clone();
        let reader_task = tokio::spawn(async move {
            loop {
                match read_server_frame(&mut rd).await {
                    Ok((kind, ts_us, payload)) => match kind {
                        SRV_PKT_CONFIG | SRV_PKT_KEYFRAME | SRV_PKT_DELTA => {
                            rd_shared.ingest_h264_frame(payload, Some(ts_us)).await;
                        }
                        SRV_PKT_JSON => {
                            rd_handle.handle_server_json(&payload, &rd_shared).await;
                        }
                        other => {
                            log::debug!("Unknown frame kind 0x{:02x} from VirtualDisplayServer", other);
                        }
                    },
                    Err(e) => {
                        if !rd_shared.exit_requested.load(Ordering::Relaxed) {
                            log::warn!("VirtualDisplayServer stream closed: {}", e);
                        }
                        break;
                    }
                }
            }
        });

        let exiting = tokio::select! {
            _ = reader_task => false,
            _ = exit_rx.wait_for(|c| c.is_some()) => true,
        };
        if exiting {
            log::info!("Daemon exiting -> shutting down VirtualDisplayServer cleanly");
            handle.send_shutdown().await;
            tokio::time::sleep(Duration::from_millis(180)).await;
        }
        writer_task.abort();

        handle.clear_connection().await;
        shared.video_ready.store(false, Ordering::Relaxed);
        shared.aa_connected.store(false, Ordering::Relaxed);
        shared.video_paused.store(false, Ordering::Relaxed);
        {
            let mut cache = shared.codec_cache.write().await;
            cache.gop_frames.clear();
            cache.gop_bytes = 0;
            cache.gop_complete = false;
            cache.sps = None;
            cache.pps = None;
            cache.combined_pkt = None;
        }
        let _ = shared.config_tx.send(shared.config_json().await);

        match tokio::time::timeout(Duration::from_millis(800), child.wait()).await {
            Ok(Ok(st)) => log::info!("VirtualDisplayServer exited ({})", st),
            _ => {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }

        if shared.exit_requested.load(Ordering::Relaxed) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        backoff_ms = (backoff_ms * 2).min(4000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aa_bridge::VideoPreset;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn viewport_alignment_enforces_even_bounds_and_landscape() {
        assert_eq!(align_direct_viewport(968, 704), (968, 704));
        assert_eq!(align_direct_viewport(969, 705), (968, 704));
        assert_eq!(align_direct_viewport(1920, 1200), (1920, 1200));
        assert_eq!(align_direct_viewport(2560, 1440), (1920, 1200));
        assert_eq!(align_direct_viewport(481, 321), (480, 320));
        // Portrait or tiny viewports fall back safely
        assert_eq!(align_direct_viewport(704, 968), (968, 704));
        assert_eq!(align_direct_viewport(320, 240), (968, 704));
    }

    #[test]
    fn control_frames_and_touch_payload_encode_correctly() {
        let f = encode_cmd_frame(CMD_SYNC_FRAME, &[]);
        assert_eq!(f, vec![0x12, 0, 0, 0, 0]);

        let p = encode_touch_payload(0, 0, &[(3, 1200, 900)], 968, 704).unwrap();
        // Coordinates clamped to (967, 703)
        assert_eq!(p.len(), 8);
        assert_eq!(&p[0..3], &[0, 0, 1]);
        assert_eq!(p[3], 3);
        assert_eq!(u16::from_be_bytes([p[4], p[5]]), 967);
        assert_eq!(u16::from_be_bytes([p[6], p[7]]), 703);

        // Rejects empty / out-of-range action_idx
        assert!(encode_touch_payload(0, 0, &[], 968, 704).is_none());
        assert!(encode_touch_payload(0, 1, &[(0, 10, 10)], 968, 704).is_none());
    }

    #[tokio::test]
    async fn server_frame_demuxer_round_trips_and_rejects_oversized() {
        let (mut client, mut server) = tokio::io::duplex(256);
        let payload = b"\x00\x00\x00\x01\x65hello";
        let ts: u64 = 123_456_789;
        server.write_u8(SRV_PKT_KEYFRAME).await.unwrap();
        server.write_u64(ts).await.unwrap();
        server.write_u32(payload.len() as u32).await.unwrap();
        server.write_all(payload).await.unwrap();
        server.flush().await.unwrap();

        let (kind, got_ts, got_data) = read_server_frame(&mut client).await.unwrap();
        assert_eq!(kind, SRV_PKT_KEYFRAME);
        assert_eq!(got_ts, ts);
        assert_eq!(got_data, payload);

        // Oversized length must return InvalidData instead of allocating
        server.write_u8(SRV_PKT_DELTA).await.unwrap();
        server.write_u64(0).await.unwrap();
        server.write_u32((MAX_SERVER_FRAME_LEN + 1) as u32).await.unwrap();
        server.flush().await.unwrap();
        let err = read_server_frame(&mut client).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn json_rpc_and_task_events_update_state_and_validate() {
        let preset = VideoPreset::from_params("720p", 30, 175);
        let shared = SharedBridgeState::new(preset, None, "full".into(), false);
        let handle = DirectBridgeHandle::new(2500);

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
        *handle.tx.write().await = Some(tx);

        // Spawn mock server responder for list_installed RPC
        let h_resp = handle.clone();
        let s_resp = shared.clone();
        let responder = tokio::spawn(async move {
            let frame = rx.recv().await.unwrap();
            assert_eq!(frame[0], CMD_JSON);
            let len = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as usize;
            let req: Value = serde_json::from_slice(&frame[5..5 + len]).unwrap();
            let id = req["id"].as_u64().unwrap();
            assert_eq!(req["cmd"], "list_installed");

            let resp = json!({
                "id": id,
                "ok": true,
                "apps": [
                    { "package": "com.google.android.youtube", "component": "com.google.android.youtube/.HomeActivity", "label": "YouTube" },
                    { "package": "bad;pkg", "component": "bad;pkg/.Evil", "label": "Bad" }
                ]
            });
            h_resp
                .handle_server_json(resp.to_string().as_bytes(), &s_resp)
                .await;
        });

        let installed = handle.list_installed(true).await.unwrap();
        responder.await.unwrap();
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].package, "com.google.android.youtube");
        assert_eq!(installed[0].label, "YouTube");

        // Async push event updates tasks_cache & broadcasts apps_update
        let mut cfg_rx = shared.config_tx.subscribe();
        let push = json!({
            "event": "tasks",
            "display_id": 42,
            "apps": [
                {
                    "task_id": 1001,
                    "package": "com.spotify.music",
                    "component": "com.spotify.music/.MainActivity",
                    "label": "Spotify",
                    "mode": "fullscreen",
                    "visible": true,
                    "focused": true
                }
            ]
        });
        handle
            .handle_server_json(push.to_string().as_bytes(), &shared)
            .await;

        let cached = handle.tasks_cache.read().await.clone();
        assert!(cached.active);
        assert_eq!(cached.display_id, Some(42));
        assert_eq!(cached.apps.len(), 1);
        assert_eq!(cached.apps[0].label, "Spotify");

        let ws_msg: Value = serde_json::from_str(&cfg_rx.recv().await.unwrap()).unwrap();
        assert_eq!(ws_msg["type"], "apps_update");
        assert_eq!(ws_msg["state"]["display_id"], 42);

        // Rejects invalid launch component before hitting RPC
        let err = handle.launch_app("com.bad/.Act;reboot").await.unwrap_err();
        assert!(matches!(err, KmActionError::BadRequest(_)));
    }

    #[test]
    fn pip_bounds_parsing_and_clamping() {
        // Valid clamping inside 968x704 VirtualDisplay
        assert_eq!(
            clamp_pip_bounds(100, 50, 320, 180, 968, 704),
            Some(TaskBounds { x: 100, y: 50, w: 320, h: 180 })
        );
        // Out-of-bounds coordinates clamp cleanly to viewport edges
        assert_eq!(
            clamp_pip_bounds(-40, 900, 320, 180, 968, 704),
            Some(TaskBounds { x: 0, y: 524, w: 320, h: 180 })
        );
        assert_eq!(
            clamp_pip_bounds(900, 600, 320, 180, 968, 704),
            Some(TaskBounds { x: 648, y: 524, w: 320, h: 180 })
        );
        // Oversized dimensions clamp to display size
        assert_eq!(
            clamp_pip_bounds(50, 50, 2000, 1500, 968, 704),
            Some(TaskBounds { x: 0, y: 0, w: 968, h: 704 })
        );
        // Below minimum 120x120 rejected
        assert_eq!(clamp_pip_bounds(0, 0, 119, 180, 968, 704), None);
        assert_eq!(clamp_pip_bounds(0, 0, 180, 80, 968, 704), None);

        // JSON bounds parsing
        let good = json!({ "x": 600, "y": 480, "w": 320, "h": 180 });
        assert_eq!(
            parse_task_bounds(Some(&good)),
            Some(TaskBounds { x: 600, y: 480, w: 320, h: 180 })
        );
        let bad_zero = json!({ "x": 0, "y": 0, "w": 0, "h": 180 });
        assert_eq!(parse_task_bounds(Some(&bad_zero)), None);
        assert_eq!(parse_task_bounds(None), None);
    }

    #[tokio::test]
    async fn move_pip_rpc_validates_clamps_and_parses_task_bounds() {
        let preset = VideoPreset::from_params("720p", 30, 175);
        let shared = SharedBridgeState::new(preset, None, "full".into(), false);
        let handle = DirectBridgeHandle::new(2500);

        // Parse tasks with optional bounds
        let tasks_val = json!([
            {
                "task_id": 2002,
                "package": "com.google.android.youtube",
                "component": "com.google.android.youtube/.HomeActivity",
                "label": "YouTube",
                "mode": "pinned",
                "visible": true,
                "focused": false,
                "bounds": { "x": 612, "y": 488, "w": 320, "h": 180 }
            }
        ]);
        let parsed = parse_direct_tasks_json(&tasks_val);
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0].bounds,
            Some(TaskBounds { x: 612, y: 488, w: 320, h: 180 })
        );

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
        *handle.tx.write().await = Some(tx);

        // Reject invalid task_id & tiny size before RPC
        let err_id = handle
            .move_pip(0, 10, 10, 320, 180, 968, 704, true)
            .await
            .unwrap_err();
        assert!(matches!(err_id, KmActionError::BadRequest(_)));
        let err_sz = handle
            .move_pip(2002, 10, 10, 80, 180, 968, 704, true)
            .await
            .unwrap_err();
        assert!(matches!(err_sz, KmActionError::BadRequest(_)));

        // Valid clamped move_pip RPC round-trip
        let h_resp = handle.clone();
        let s_resp = shared.clone();
        let responder = tokio::spawn(async move {
            let frame = rx.recv().await.unwrap();
            assert_eq!(frame[0], CMD_JSON);
            let len = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as usize;
            let req: Value = serde_json::from_slice(&frame[5..5 + len]).unwrap();
            let id = req["id"].as_u64().unwrap();
            assert_eq!(req["cmd"], "move_pip");
            assert_eq!(req["task_id"], 2002);
            assert_eq!(req["x"], 648); // clamped from 900
            assert_eq!(req["y"], 0); // clamped from -20
            assert_eq!(req["w"], 320);
            assert_eq!(req["h"], 180);
            assert_eq!(req["final"], true);

            let resp = json!({
                "id": id,
                "ok": true,
                "bounds": { "x": 648, "y": 0, "w": 320, "h": 180 }
            });
            h_resp
                .handle_server_json(resp.to_string().as_bytes(), &s_resp)
                .await;
        });

        let got = handle
            .move_pip(2002, 900, -20, 320, 180, 968, 704, true)
            .await
            .unwrap();
        responder.await.unwrap();
        assert_eq!(got, TaskBounds { x: 648, y: 0, w: 320, h: 180 });

        // Server async pip_bounds event updates tasks_cache (mode + bounds) & broadcasts to WS
        *handle.tasks_cache.write().await = KmState {
            active: true,
            display_id: Some(42),
            home_task_id: None,
            apps: parsed,
        };
        let mut cfg_rx = shared.config_tx.subscribe();
        let pip_ev = json!({
            "event": "pip_bounds",
            "task_id": 2002,
            "ok": true,
            "mode": "freeform",
            "bounds": { "x": 120, "y": 80, "w": 464, "h": 261 }
        });
        handle
            .handle_server_json(pip_ev.to_string().as_bytes(), &shared)
            .await;
        let updated = handle.tasks_cache.read().await.clone();
        assert_eq!(updated.apps[0].mode, "freeform");
        assert_eq!(
            updated.apps[0].bounds,
            Some(TaskBounds { x: 120, y: 80, w: 464, h: 261 })
        );
        let ws_pip_ev: Value = serde_json::from_str(&cfg_rx.recv().await.unwrap()).unwrap();
        assert_eq!(ws_pip_ev["type"], "pip_bounds");
        assert_eq!(ws_pip_ev["mode"], "freeform");
        assert_eq!(ws_pip_ev["bounds"]["x"], 120);
    }
}
