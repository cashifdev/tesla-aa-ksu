use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use android_auto::{
    AndroidAutoAudioInputTrait, AndroidAutoAudioOutputTrait, AndroidAutoConfiguration,
    AndroidAutoInputChannelTrait, AndroidAutoMainTrait, AndroidAutoMessage,
    AndroidAutoSensorTrait, AndroidAutoVideoChannelTrait, AudioChannelType, HeadUnitInfo,
    InputConfiguration, SendableAndroidAutoMessage, SensorInformation, VideoConfiguration, Wifi,
    protobuf::MessageField,
};
use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock, broadcast, mpsc, watch};

use crate::direct_bridge::{DirectBridgeHandle, InstalledApp, align_direct_viewport};
use crate::h264::{combine_sps_pps, inspect_annexb};
use crate::phone_health::PhoneHealthReader;
use crate::video_stats::{VideoStats, epoch_ms};

pub const PKT_CONFIG: u8 = 0x01;
pub const PKT_KEYFRAME: u8 = 0x02;
pub const PKT_DELTA: u8 = 0x03;

/// Broadcast ring size (~3.2s at 30fps, ~1.6s at 60fps) so stalled browsers recover onto a fresh IDR fast.
pub const VIDEO_BROADCAST_CAP: usize = 96;
/// Max cached GOP length and byte budget so connect/reconnect bursts stay snappy on car Wi-Fi.
pub const MAX_GOP_FRAMES: usize = 180;
pub const MAX_GOP_BYTES: usize = 512 * 1024;
/// Minimum interval between VideoFocus false->true keyframe toggles.
const KF_COOLDOWN_MS: u64 = 1200;

/// Max time we allow `dumpsys` / `cmd` / `input` to run for Koala Mirror control before giving up.
const SHELL_CMD_TIMEOUT: Duration = Duration::from_millis(1500);
/// Cache directory for extracted Koala Mirror app launcher PNG icons.
pub const KM_ICON_CACHE_DIR: &str = "/data/adb/tesla_aa_ksu/icons";
/// Compiled dex helper that extracts crisp squircle app icons via PackageManager/Resources.
const KM_ICON_DEX_PATH: &str = "/data/adb/modules/tesla_aa_ksu/bin/IconExtractor.dex";
/// Max time we allow `app_process64` IconExtractor to run before timing out.
const KM_ICON_TIMEOUT: Duration = Duration::from_secs(4);
/// Negative-cache TTL so broken/iconless packages don't repeatedly spawn `app_process64`.
const KM_ICON_NEG_TTL: Duration = Duration::from_secs(60);
/// Minimum cached PNG size in bytes to treat an on-disk icon as valid.
const KM_ICON_MIN_BYTES: usize = 64;
/// Koala Mirror launcher home activity on its virtual projection display.
pub const KM_HOME_COMPONENT: &str = "com.koalamirror.launcher/.ProjectionHomeActivity";
/// Idle time without any browser client before the AA H.264 encoder is paused.
const IDLE_PAUSE_DELAY: Duration = Duration::from_secs(4);
/// Largest viewport dimension we accept from a browser (sanity bound).
const MAX_VIEWPORT_DIM: u16 = 8192;

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Write a file atomically (tmp + rename) so concurrent readers (ctl.sh `. config.env`,
/// KernelSU WebUI) never observe a truncated / half-written file.
pub fn write_file_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp{}.{}", std::process::id(), seq));
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[derive(Clone, Debug)]
pub struct VideoPreset {
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub dpi: u16,
    pub resolution_enum: Wifi::video_resolution::Enum,
    pub fps_enum: Wifi::video_fps::Enum,
}

impl VideoPreset {
    pub fn from_params(res: &str, fps: u16, dpi: u16) -> Self {
        let (width, height, resolution_enum) = match res.to_lowercase().as_str() {
            "480p" | "800x480" => (800, 480, Wifi::video_resolution::Enum::_480p),
            "1080p" | "1920x1080" => (1920, 1080, Wifi::video_resolution::Enum::_1080p),
            "1440p" | "2560x1440" => (2560, 1440, Wifi::video_resolution::Enum::_1440p),
            _ => (1280, 720, Wifi::video_resolution::Enum::_720p),
        };
        let (fps_val, fps_enum) = if fps <= 30 {
            (30, Wifi::video_fps::Enum::_30)
        } else {
            (60, Wifi::video_fps::Enum::_60)
        };
        Self {
            width,
            height,
            fps: fps_val,
            dpi,
            resolution_enum,
            fps_enum,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplayLayout {
    pub width: u16,
    pub height: u16,
    pub margin_w: u16,
    pub margin_h: u16,
    pub active_w: u16,
    pub active_h: u16,
    pub viewport_w: u16,
    pub viewport_h: u16,
}

impl DisplayLayout {
    pub fn native(preset: &VideoPreset) -> Self {
        Self {
            width: preset.width,
            height: preset.height,
            margin_w: 0,
            margin_h: 0,
            active_w: preset.width,
            active_h: preset.height,
            viewport_w: preset.width,
            viewport_h: preset.height,
        }
    }

    /// Exact margin-free layout for Direct Root Apps Mode (even-aligned native Tesla viewport).
    pub fn direct_native(vw: u16, vh: u16) -> Self {
        let (w, h) = align_direct_viewport(vw, vh);
        Self {
            width: w,
            height: h,
            margin_w: 0,
            margin_h: 0,
            active_w: w,
            active_h: h,
            viewport_w: vw,
            viewport_h: vh,
        }
    }

    /// Compute exact even margins inside container (preset.width x preset.height)
    /// to match a landscape Tesla browser viewport (vw x vh) edge-to-edge with zero distortion.
    pub fn from_viewport(preset: &VideoPreset, vw: u16, vh: u16) -> Self {
        if vw < 320 || vh < 240 || vw <= vh {
            return Self::native(preset);
        }
        let target_aspect = (vw as f64 / vh as f64).clamp(1.0, 2.4);
        let container_aspect = preset.width as f64 / preset.height as f64;

        let (active_w, active_h) = if target_aspect < container_aspect {
            let ah = preset.height as u32;
            let aw = ((ah as f64 * target_aspect).round() as u32)
                .clamp(400, preset.width as u32)
                & !1;
            (aw as u16, ah as u16)
        } else {
            let aw = preset.width as u32;
            let ah = ((aw as f64 / target_aspect).round() as u32)
                .clamp(320, preset.height as u32)
                & !1;
            (aw as u16, ah as u16)
        };

        let margin_w = (preset.width.saturating_sub(active_w)) & !1;
        let margin_h = (preset.height.saturating_sub(active_h)) & !1;
        Self {
            width: preset.width,
            height: preset.height,
            margin_w,
            margin_h,
            active_w: preset.width - margin_w,
            active_h: preset.height - margin_h,
            viewport_w: vw,
            viewport_h: vh,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct SavedViewport {
    w: u16,
    h: u16,
}

#[derive(Clone)]
pub struct VideoPacket {
    pub seq: u64,
    pub kind: u8,
    pub bytes: Bytes,
    pub enqueued_at: Instant,
}

#[derive(Default)]
pub struct CodecCache {
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub combined_pkt: Option<Bytes>,
    pub gop_frames: Vec<VideoPacket>,
    pub gop_bytes: usize,
    pub gop_complete: bool,
}

impl CodecCache {
    pub fn clear_gop(&mut self) {
        self.gop_frames.clear();
        self.gop_bytes = 0;
        self.gop_complete = false;
    }

    pub fn push_keyframe(&mut self, pkt: VideoPacket) {
        self.gop_frames.clear();
        if pkt.bytes.len() <= MAX_GOP_BYTES {
            self.gop_bytes = pkt.bytes.len();
            self.gop_frames.push(pkt);
            self.gop_complete = true;
        } else {
            self.gop_bytes = 0;
            self.gop_complete = false;
        }
    }

    pub fn push_delta(&mut self, pkt: VideoPacket) {
        if self.gop_complete {
            if self.gop_frames.len() < MAX_GOP_FRAMES
                && self.gop_bytes + pkt.bytes.len() <= MAX_GOP_BYTES
            {
                self.gop_bytes += pkt.bytes.len();
                self.gop_frames.push(pkt);
            } else {
                self.clear_gop();
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskBounds {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct KmAppInfo {
    pub task_id: u32,
    pub package: String,
    pub component: String, // "pkg/.Activity" or "pkg/cls"
    pub label: String,     // friendly display name
    pub mode: String,      // "fullscreen", "pinned", "freeform", etc.
    pub visible: bool,
    pub focused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<TaskBounds>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct KmState {
    pub active: bool,
    pub display_id: Option<u32>,
    pub home_task_id: Option<u32>,
    pub apps: Vec<KmAppInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KmActionError {
    BadRequest(String),
    Forbidden(String),
    NotFound(String),
    NotActive(String),
    Busy(String),
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KmIconError {
    BadRequest(String),
    NotFound(String),
    Failed(String),
}

struct BusyGuard<'a>(&'a AtomicBool);

impl<'a> BusyGuard<'a> {
    fn try_acquire(flag: &'a AtomicBool) -> Option<Self> {
        if flag.swap(true, Ordering::AcqRel) {
            None
        } else {
            Some(Self(flag))
        }
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct SharedBridgeState {
    pub started_at: Instant,
    pub mode: String,
    pub apps_bitrate_kbps: u32,
    pub left_hand: bool,
    pub preset: VideoPreset,
    pub viewport_file: Option<PathBuf>,
    pub screen_mode: String,
    pub layout: RwLock<DisplayLayout>,
    pub aa_connected: AtomicBool,
    pub video_ready: AtomicBool,
    pub video_paused: AtomicBool,
    pub frames_rx: AtomicU64,
    pub bytes_rx: AtomicU64,
    pub video_seq: AtomicU64,
    pub video_stats: VideoStats,
    pub phone_health: PhoneHealthReader,
    pub active_clients: AtomicU64,
    pub night_mode: AtomicBool,
    pub last_kf_toggle_ms: AtomicU64,
    /// Ensures at most one deferred keyframe retry task sleeps inside the cooldown window.
    pub kf_deferred_scheduled: AtomicBool,
    /// Snapshot of `video_stats.idr_rx` when a deferred retry was requested; if a newer IDR
    /// arrives before cooldown expires, the deferred toggle is skipped.
    pub kf_pending_idr_count: AtomicU64,
    /// Bumped on every client connect/disconnect so stale idle-pause timers become no-ops.
    pub idle_gen: AtomicU64,
    /// Prevents overlapping Koala Mirror navigation/action shell calls on rapid button taps.
    pub km_nav_busy: AtomicBool,
    /// Prevents overlapping `/api/km/apps` polls from piling up `dumpsys` processes.
    pub km_poll_busy: AtomicBool,
    /// Last observed Koala Mirror display state (returned if a concurrent poll is in flight).
    pub km_cache: RwLock<KmState>,
    /// Serializes `app_process64` icon extraction so parallel requests never spawn concurrent JVMs.
    pub icon_lock: Arc<Mutex<()>>,
    /// Short-lived negative cache for packages whose icon extraction recently failed.
    pub icon_neg_cache: RwLock<HashMap<String, Instant>>,
    pub exit_requested: AtomicBool,
    /// Set to `Some(code)` to trigger a graceful HTTPS shutdown followed by `exit(code)`.
    pub exit_tx: watch::Sender<Option<i32>>,
    pub codec_cache: RwLock<CodecCache>,
    pub video_tx: broadcast::Sender<VideoPacket>,
    pub config_tx: broadcast::Sender<String>,
    pub aa_cmd_tx: RwLock<Option<mpsc::Sender<SendableAndroidAutoMessage>>>,
    /// Present when running in Direct Root "Apps Mode" (`MODE=apps`).
    pub direct: Option<Arc<DirectBridgeHandle>>,
}

impl SharedBridgeState {
    #[cfg(test)]
    pub fn new(
        preset: VideoPreset,
        viewport_file: Option<PathBuf>,
        screen_mode: String,
        night_mode: bool,
    ) -> Arc<Self> {
        Self::new_with_mode(
            preset,
            viewport_file,
            screen_mode,
            night_mode,
            "aa".into(),
            2500,
            true,
        )
    }

    pub fn new_with_mode(
        preset: VideoPreset,
        viewport_file: Option<PathBuf>,
        screen_mode: String,
        night_mode: bool,
        mode: String,
        apps_bitrate_kbps: u32,
        left_hand: bool,
    ) -> Arc<Self> {
        let is_apps = mode == "apps";
        let apps_bitrate_kbps = apps_bitrate_kbps.clamp(1000, 10000);
        let mut initial_layout = if is_apps {
            DisplayLayout::direct_native(968, 704)
        } else {
            DisplayLayout::native(&preset)
        };
        if is_apps || screen_mode != "16_9" {
            if let Some(ref vf) = viewport_file {
                if let Ok(txt) = std::fs::read_to_string(vf) {
                    if let Ok(sv) = serde_json::from_str::<SavedViewport>(&txt) {
                        initial_layout = if is_apps {
                            DisplayLayout::direct_native(sv.w, sv.h)
                        } else {
                            DisplayLayout::from_viewport(&preset, sv.w, sv.h)
                        };
                        log::info!(
                            "Loaded saved Tesla viewport {}x{} -> active {}x{} (margins {}x{}, mode={})",
                            sv.w,
                            sv.h,
                            initial_layout.active_w,
                            initial_layout.active_h,
                            initial_layout.margin_w,
                            initial_layout.margin_h,
                            mode
                        );
                    }
                }
            }
        }
        let (video_tx, _) = broadcast::channel(VIDEO_BROADCAST_CAP);
        let (config_tx, _) = broadcast::channel(16);
        let (exit_tx, _) = watch::channel(None);
        let direct = if is_apps {
            Some(DirectBridgeHandle::new(apps_bitrate_kbps))
        } else {
            None
        };
        Arc::new(Self {
            started_at: Instant::now(),
            mode,
            apps_bitrate_kbps,
            left_hand,
            preset,
            viewport_file,
            screen_mode,
            layout: RwLock::new(initial_layout),
            aa_connected: AtomicBool::new(false),
            video_ready: AtomicBool::new(false),
            video_paused: AtomicBool::new(false),
            frames_rx: AtomicU64::new(0),
            bytes_rx: AtomicU64::new(0),
            video_seq: AtomicU64::new(0),
            video_stats: VideoStats::default(),
            phone_health: PhoneHealthReader::new(),
            active_clients: AtomicU64::new(0),
            night_mode: AtomicBool::new(night_mode),
            last_kf_toggle_ms: AtomicU64::new(0),
            kf_deferred_scheduled: AtomicBool::new(false),
            kf_pending_idr_count: AtomicU64::new(0),
            idle_gen: AtomicU64::new(0),
            km_nav_busy: AtomicBool::new(false),
            km_poll_busy: AtomicBool::new(false),
            km_cache: RwLock::new(KmState::default()),
            icon_lock: Arc::new(Mutex::new(())),
            icon_neg_cache: RwLock::new(HashMap::new()),
            exit_requested: AtomicBool::new(false),
            exit_tx,
            codec_cache: RwLock::new(CodecCache::default()),
            video_tx,
            config_tx,
            aa_cmd_tx: RwLock::new(None),
            direct,
        })
    }

    pub fn is_apps_mode(&self) -> bool {
        self.direct.is_some()
    }

    pub fn is_launcher_visible(&self) -> bool {
        self.direct
            .as_ref()
            .is_some_and(|d| d.launcher_visible.load(Ordering::Relaxed))
    }

    pub fn current_apps_bitrate_kbps(&self) -> u32 {
        self.direct
            .as_ref()
            .map(|d| d.bitrate_kbps.load(Ordering::Relaxed))
            .unwrap_or(self.apps_bitrate_kbps)
    }

    pub async fn set_apps_bitrate_live(&self, kbps: u32) {
        if let Some(ref direct) = self.direct {
            direct.set_bitrate(kbps).await;
        }
    }

    pub async fn config_json(&self) -> String {
        let l = *self.layout.read().await;
        serde_json::json!({
            "type": "config",
            "mode": self.mode,
            "appsBitrateKbps": self.current_apps_bitrate_kbps(),
            "launcherVisible": self.is_launcher_visible(),
            "width": l.width,
            "height": l.height,
            "marginW": l.margin_w,
            "marginH": l.margin_h,
            "activeW": l.active_w,
            "activeH": l.active_h,
            "screenMode": self.screen_mode,
            "leftHand": self.left_hand,
            "nightMode": self.night_mode.load(Ordering::Relaxed),
            "fps": self.preset.fps,
            "aaConnected": self.aa_connected.load(Ordering::Relaxed),
            "videoPaused": self.video_paused.load(Ordering::Relaxed),
        })
        .to_string()
    }

    /// Lightweight live heartbeat pushed to every browser every few seconds.
    pub fn status_json(&self) -> String {
        serde_json::json!({
            "type": "status",
            "mode": self.mode,
            "appsBitrateKbps": self.current_apps_bitrate_kbps(),
            "launcherVisible": self.is_launcher_visible(),
            "uptimeS": self.started_at.elapsed().as_secs(),
            "aaConnected": self.aa_connected.load(Ordering::Relaxed),
            "videoReady": self.video_ready.load(Ordering::Relaxed),
            "videoPaused": self.video_paused.load(Ordering::Relaxed),
            "nightMode": self.night_mode.load(Ordering::Relaxed),
            "clients": self.active_clients.load(Ordering::Relaxed),
            "video": self.video_stats.brief_json(),
            "phone": self.phone_health.brief_json(),
        })
        .to_string()
    }

    /// Request a clean process exit so the `ctl.sh` supervisor restarts us.
    ///
    /// Browsers are told *why* (`restarting` message) so they can show "Adapting" /
    /// "Applying" instead of a generic error, HTTP responses get time to flush, then the
    /// HTTPS server shuts down gracefully. A hard fallback guarantees we never hang.
    pub fn request_exit(&self, code: i32, reason: &str) {
        if self.exit_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        log::info!("Exit requested (code={}, reason={}) -> graceful restart via supervisor", code, reason);
        let _ = self.config_tx.send(
            serde_json::json!({ "type": "restarting", "reason": reason, "code": code }).to_string(),
        );
        let tx = self.exit_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            tx.send_replace(Some(code));
            tokio::time::sleep(Duration::from_millis(2500)).await;
            log::warn!("Graceful shutdown did not finish in time -> forcing exit({})", code);
            std::process::exit(code);
        });
    }

    /// Auto-adapt display resolution / AA VideoConfig margins to match landscape Tesla viewport edge-to-edge.
    pub async fn update_viewport(&self, vw: u16, vh: u16) -> bool {
        let is_apps = self.is_apps_mode();
        // Ignore portrait / absurd viewports or (in AA mode) when user explicitly locked 16:9 widescreen layout
        if (!is_apps && self.screen_mode == "16_9")
            || vw < 480
            || vh < 320
            || vw <= vh
            || vw > MAX_VIEWPORT_DIM
            || vh > MAX_VIEWPORT_DIM
        {
            return false;
        }
        // Two browsers with different viewports would otherwise ping-pong restarts forever.
        if self.active_clients.load(Ordering::Relaxed) > 1 {
            log::debug!("Ignoring viewport {}x{}: multiple browser clients connected", vw, vh);
            return false;
        }
        if self.exit_requested.load(Ordering::Relaxed) {
            return false;
        }
        let next = if is_apps {
            DisplayLayout::direct_native(vw, vh)
        } else {
            DisplayLayout::from_viewport(&self.preset, vw, vh)
        };
        let changed = {
            let mut cur = self.layout.write().await;
            let same = if is_apps {
                cur.active_w.abs_diff(next.active_w) <= 8 && cur.active_h.abs_diff(next.active_h) <= 8
            } else {
                cur.margin_w.abs_diff(next.margin_w) <= 8 && cur.margin_h.abs_diff(next.margin_h) <= 8
            };
            if same {
                false
            } else {
                *cur = next;
                true
            }
        };

        if changed {
            log::info!(
                "Adapting {} display to Tesla viewport {}x{} -> active {}x{} (margins {}x{})",
                self.mode,
                vw,
                vh,
                next.active_w,
                next.active_h,
                next.margin_w,
                next.margin_h
            );
            if let Some(ref vf) = self.viewport_file {
                if let Ok(json) = serde_json::to_string(&SavedViewport { w: vw, h: vh }) {
                    if let Err(e) = write_file_atomic(vf, json.as_bytes()) {
                        log::warn!("Failed to persist viewport to {:?}: {}", vf, e);
                    }
                }
            }
            // Exit cleanly so supervisor restarts the bridge/display at the exact adapted size
            self.request_exit(0, "viewport");
        }
        changed
    }

    pub async fn send_aa_message(&self, msg: AndroidAutoMessage) {
        // Never inject frames before AA SSL handshake & video channel open complete (prevents TLS NoOutput crash)
        if !self.video_ready.load(Ordering::Relaxed) {
            return;
        }
        let tx = { self.aa_cmd_tx.read().await.clone() };
        if let Some(tx) = tx {
            let _ = tx.try_send(msg.sendable());
        }
    }

    pub async fn send_touch(&self, action: u8, action_index: u32, pointers: &[(u32, u32, u32)]) {
        let layout = *self.layout.read().await;
        if let Some(ref direct) = self.direct {
            direct
                .send_touch(action, action_index, pointers, layout.active_w, layout.active_h)
                .await;
            return;
        }
        let touch_action = match action {
            0 => Wifi::touch_action::Enum::PRESS,
            1 => Wifi::touch_action::Enum::RELEASE,
            2 => Wifi::touch_action::Enum::DRAG,
            5 => Wifi::touch_action::Enum::POINTER_DOWN,
            6 => Wifi::touch_action::Enum::POINTER_UP,
            _ => return,
        };
        let mut te = Wifi::TouchEvent::new();
        te.set_touch_action(touch_action);
        te.set_action_index(action_index);
        let max_x = (layout.active_w as u32).saturating_sub(1);
        let max_y = (layout.active_h as u32).saturating_sub(1);
        for &(id, x, y) in pointers {
            let mut tl = Wifi::TouchLocation::new();
            tl.set_pointer_id(id);
            tl.set_x(x.min(max_x));
            tl.set_y(y.min(max_y));
            te.touch_location.push(tl);
        }
        let mut ev = Wifi::InputEventIndication::new();
        ev.set_timestamp(now_micros());
        ev.touch_event = MessageField::some(te);
        self.send_aa_message(AndroidAutoMessage::Input(ev)).await;
    }

    pub async fn send_keycode(&self, keycode: u32) {
        if let Some(ref direct) = self.direct {
            direct.send_key(keycode).await;
            return;
        }
        for pressed in [true, false] {
            let mut be = Wifi::ButtonEvent::new();
            be.set_scan_code(keycode);
            be.set_is_pressed(pressed);
            be.set_meta(0);
            be.set_long_press(false);
            let mut bes = Wifi::ButtonEvents::new();
            bes.button_events.push(be);
            let mut ev = Wifi::InputEventIndication::new();
            ev.set_timestamp(now_micros());
            ev.button_event = MessageField::some(bes);
            self.send_aa_message(AndroidAutoMessage::Input(ev)).await;
            if pressed {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }

    /// Return the current opened apps state (Direct VirtualDisplay in Apps Mode, or Koala Mirror in AA Mode).
    pub async fn get_km_state(&self) -> KmState {
        if let Some(ref direct) = self.direct {
            return direct.list_tasks().await;
        }
        let Some(_guard) = BusyGuard::try_acquire(&self.km_poll_busy) else {
            return self.km_cache.read().await.clone();
        };
        let state = inspect_koalamirror_display().await;
        *self.km_cache.write().await = state.clone();
        state
    }

    /// Smart Home: in Direct Apps Mode, minimizes to the browser HTML launcher overlay;
    /// in AA Mode, brings Koala Mirror Home to front if active, otherwise sends AA KEYCODE_HOME.
    pub async fn smart_home(&self) {
        if let Some(ref direct) = self.direct {
            let _ = direct.minimize(None).await;
            let _ = self.config_tx.send(self.config_json().await);
            return;
        }
        let Some(_guard) = BusyGuard::try_acquire(&self.km_nav_busy) else {
            return;
        };
        let km = inspect_koalamirror_display().await;
        *self.km_cache.write().await = km.clone();
        if km.active {
            if let Some(km_disp) = km.display_id {
                log::info!(
                    "Smart Home -> bringing Koala Mirror Home to front on virtual display #{}",
                    km_disp
                );
                if let Err(e) = km_launch_home(km_disp).await {
                    log::warn!("Smart Home: Koala Mirror home launch failed: {}", e);
                }
                return;
            }
        }
        self.send_keycode(3).await;
    }

    /// Smart Back: in Direct Apps Mode, injects KEYCODE_BACK (4) via Binder directly onto our
    /// VirtualDisplay (<1ms); in AA Mode, routes to Koala Mirror display or AA.
    pub async fn smart_back(&self) {
        if let Some(ref direct) = self.direct {
            direct.send_key(4).await;
            return;
        }
        let Some(_guard) = BusyGuard::try_acquire(&self.km_nav_busy) else {
            return;
        };
        let km = inspect_koalamirror_display().await;
        *self.km_cache.write().await = km.clone();
        if km.active {
            if let Some(km_disp) = km.display_id {
                log::info!(
                    "Smart Back -> injecting KEYCODE_BACK into Koala Mirror virtual display #{}",
                    km_disp
                );
                let disp_str = km_disp.to_string();
                match run_cmd_with_timeout("input", &["-d", &disp_str, "keyevent", "4"]).await {
                    Some(out) if out.status.success() => {}
                    Some(out) => {
                        log::warn!(
                            "Smart Back: `input -d {} keyevent 4` failed: {}",
                            km_disp,
                            cmd_error_detail(&out)
                        );
                    }
                    None => {
                        log::warn!("Smart Back: `input -d {} keyevent 4` timed out", km_disp);
                    }
                }
                return;
            }
        }
        self.send_keycode(4).await;
    }

    /// Focus / maximize an opened app fullscreen on our VirtualDisplay (Apps Mode) or Koala Mirror (AA Mode).
    pub async fn km_focus(
        &self,
        component: Option<&str>,
        task_id: Option<u32>,
    ) -> Result<(), KmActionError> {
        if let Some(ref direct) = self.direct {
            direct.focus_task(component, task_id).await?;
            let _ = self.config_tx.send(self.config_json().await);
            return Ok(());
        }
        if let Some(comp) = component {
            if !is_valid_component(comp) {
                return Err(KmActionError::BadRequest(format!(
                    "Invalid component '{}'",
                    comp
                )));
            }
        }
        let Some(_guard) = BusyGuard::try_acquire(&self.km_nav_busy) else {
            return Err(KmActionError::Busy("Another Koala Mirror action is in progress".into()));
        };
        let km = inspect_koalamirror_display().await;
        *self.km_cache.write().await = km.clone();
        let km_disp = match (km.active, km.display_id) {
            (true, Some(d)) => d,
            _ => return Err(KmActionError::NotActive("Koala Mirror is not active".into())),
        };

        let target_comp = if let Some(comp) = component {
            comp.to_string()
        } else if let Some(tid) = task_id {
            km.apps
                .iter()
                .find(|a| a.task_id == tid)
                .map(|a| a.component.clone())
                .filter(|c| is_valid_component(c))
                .ok_or_else(|| {
                    KmActionError::NotFound(format!(
                        "Task #{} not found on Koala Mirror display",
                        tid
                    ))
                })?
        } else {
            return Err(KmActionError::BadRequest(
                "Missing component or task_id".into(),
            ));
        };

        log::info!(
            "KM Focus -> maximizing '{}' on display #{}",
            target_comp,
            km_disp
        );
        let disp_str = km_disp.to_string();
        let out = run_cmd_with_timeout(
            "cmd",
            &[
                "activity",
                "start",
                "--display",
                &disp_str,
                "-f",
                "0x10200000",
                "--windowingMode",
                "1",
                "-n",
                &target_comp,
            ],
        )
        .await
        .ok_or_else(|| KmActionError::Failed("Command timed out".into()))?;
        if !out.status.success() {
            return Err(KmActionError::Failed(cmd_error_detail(&out)));
        }
        Ok(())
    }

    /// Minimize the current app (or un-pin a PiP task to background in Apps Mode; KM Home in AA Mode).
    pub async fn km_minimize(&self, task_id: Option<u32>) -> Result<(), KmActionError> {
        if let Some(ref direct) = self.direct {
            direct.minimize(task_id).await?;
            let _ = self.config_tx.send(self.config_json().await);
            return Ok(());
        }
        let Some(_guard) = BusyGuard::try_acquire(&self.km_nav_busy) else {
            return Err(KmActionError::Busy("Another Koala Mirror action is in progress".into()));
        };
        let km = inspect_koalamirror_display().await;
        *self.km_cache.write().await = km.clone();
        let km_disp = match (km.active, km.display_id) {
            (true, Some(d)) => d,
            _ => return Err(KmActionError::NotActive("Koala Mirror is not active".into())),
        };
        log::info!(
            "KM Minimize -> returning to Koala Mirror Home on display #{}",
            km_disp
        );
        km_launch_home(km_disp).await.map_err(KmActionError::Failed)
    }

    /// Close an opened non-protected task on our VirtualDisplay (Apps Mode) or Koala Mirror (AA Mode).
    pub async fn km_close(
        &self,
        task_id: Option<u32>,
        package: Option<&str>,
        component: Option<&str>,
    ) -> Result<(), KmActionError> {
        if let Some(ref direct) = self.direct {
            direct.close_task(task_id, package, component).await?;
            let _ = self.config_tx.send(self.config_json().await);
            return Ok(());
        }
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
        let Some(_guard) = BusyGuard::try_acquire(&self.km_nav_busy) else {
            return Err(KmActionError::Busy("Another Koala Mirror action is in progress".into()));
        };
        let km = inspect_koalamirror_display().await;
        *self.km_cache.write().await = km.clone();
        if !km.active {
            return Err(KmActionError::NotActive("Koala Mirror is not active".into()));
        }
        if km.home_task_id == Some(tid) {
            return Err(KmActionError::Forbidden(
                "Refusing to close Koala Mirror Home".into(),
            ));
        }
        let target_app = km.apps.iter().find(|a| a.task_id == tid).ok_or_else(|| {
            KmActionError::NotFound(format!(
                "Task #{} is not an open user app on Koala Mirror",
                tid
            ))
        })?;
        if is_protected_package(&target_app.package) {
            return Err(KmActionError::Forbidden(
                "Refusing to close protected package".into(),
            ));
        }

        log::info!(
            "KM Close -> removing task #{} ({}) from Koala Mirror",
            tid,
            target_app.package
        );
        let tid_str = tid.to_string();
        let out = run_cmd_with_timeout("cmd", &["activity", "stack", "remove", &tid_str])
            .await
            .ok_or_else(|| KmActionError::Failed("Command timed out".into()))?;
        if !out.status.success() {
            return Err(KmActionError::Failed(cmd_error_detail(&out)));
        }
        Ok(())
    }

    /// Launch any installed app directly onto our VirtualDisplay (Direct Apps Mode only).
    pub async fn direct_launch(&self, component: &str) -> Result<(), KmActionError> {
        let Some(ref direct) = self.direct else {
            return Err(KmActionError::NotActive(
                "Direct Apps Mode is not active".into(),
            ));
        };
        direct.launch_app(component).await?;
        let _ = self.config_tx.send(self.config_json().await);
        Ok(())
    }

    /// Move or resize a floating PiP task on our VirtualDisplay (Direct Apps Mode only).
    pub async fn km_move_pip(
        &self,
        task_id: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        is_final: bool,
    ) -> Result<TaskBounds, KmActionError> {
        let Some(ref direct) = self.direct else {
            return Err(KmActionError::NotActive(
                "Direct Apps Mode is not active".into(),
            ));
        };
        let layout = *self.layout.read().await;
        direct
            .move_pip(task_id, x, y, w, h, layout.active_w, layout.active_h, is_final)
            .await
    }

    /// Low-latency fire-and-forget PiP drag update over WebSocket (Direct Apps Mode only).
    pub async fn send_move_pip_fast(
        &self,
        task_id: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        is_final: bool,
    ) {
        let Some(ref direct) = self.direct else {
            return;
        };
        let layout = *self.layout.read().await;
        direct
            .move_pip_fast(task_id, x, y, w, h, layout.active_w, layout.active_h, is_final)
            .await;
    }

    /// Return installed launcher apps for the browser app grid (Direct Apps Mode).
    pub async fn direct_installed_apps(&self, force: bool) -> Result<Vec<InstalledApp>, String> {
        let Some(ref direct) = self.direct else {
            return Ok(Vec::new());
        };
        direct.list_installed(force).await
    }

    async fn is_icon_neg_cached(&self, pkg: &str) -> bool {
        let neg = self.icon_neg_cache.read().await;
        neg.get(pkg)
            .is_some_and(|ts| ts.elapsed() < KM_ICON_NEG_TTL)
    }

    async fn record_icon_miss(&self, pkg: &str) {
        let mut neg = self.icon_neg_cache.write().await;
        let now = Instant::now();
        neg.retain(|_, ts| now.saturating_duration_since(*ts) < KM_ICON_NEG_TTL);
        if neg.len() >= 256 {
            neg.clear();
        }
        neg.insert(pkg.to_string(), now);
    }

    /// Return cached 96x96 launcher PNG bytes for `pkg`, or extract on demand via `IconExtractor.dex`.
    pub async fn get_or_extract_km_icon(&self, pkg: &str) -> Result<Vec<u8>, KmIconError> {
        self.get_or_extract_km_icon_in(pkg, Path::new(KM_ICON_CACHE_DIR), KM_ICON_DEX_PATH)
            .await
    }

    async fn get_or_extract_km_icon_in(
        &self,
        pkg: &str,
        cache_dir: &Path,
        dex_path: &str,
    ) -> Result<Vec<u8>, KmIconError> {
        if !is_valid_package(pkg) {
            return Err(KmIconError::BadRequest(format!(
                "Invalid package '{}'",
                pkg
            )));
        }

        let out_path = cache_dir.join(format!("{}.png", pkg));

        // Fast path: already cached on disk (zero subprocess overhead).
        if let Ok(bytes) = tokio::fs::read(&out_path).await {
            if bytes.len() > KM_ICON_MIN_BYTES {
                return Ok(bytes);
            }
        }

        if self.is_icon_neg_cached(pkg).await {
            return Err(KmIconError::NotFound(format!(
                "Icon unavailable for '{}'",
                pkg
            )));
        }

        // Serialize `app_process64` invocations so parallel browser requests never spawn concurrent JVMs.
        let _guard = self.icon_lock.lock().await;

        // Double-checked locking: re-check disk cache and negative cache after acquiring the lock.
        if let Ok(bytes) = tokio::fs::read(&out_path).await {
            if bytes.len() > KM_ICON_MIN_BYTES {
                return Ok(bytes);
            }
        }
        if self.is_icon_neg_cached(pkg).await {
            return Err(KmIconError::NotFound(format!(
                "Icon unavailable for '{}'",
                pkg
            )));
        }

        if let Err(e) = tokio::fs::create_dir_all(cache_dir).await {
            log::warn!("Failed to create icon cache dir {:?}: {}", cache_dir, e);
        }

        let classpath = format!("-Djava.class.path={}", dex_path);
        let out_path_str = out_path.to_string_lossy().into_owned();
        let child = tokio::process::Command::new("app_process64")
            .args([
                classpath.as_str(),
                "/",
                "IconExtractor",
                pkg,
                out_path_str.as_str(),
                "96",
            ])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();

        match tokio::time::timeout(KM_ICON_TIMEOUT, child).await {
            Ok(Ok(out)) if out.status.success() => match tokio::fs::read(&out_path).await {
                Ok(bytes) if bytes.len() > KM_ICON_MIN_BYTES => Ok(bytes),
                Ok(_) => {
                    self.record_icon_miss(pkg).await;
                    log::warn!(
                        "IconExtractor succeeded for '{}' but PNG file is missing or too small",
                        pkg
                    );
                    Err(KmIconError::NotFound(format!(
                        "Icon unavailable for '{}'",
                        pkg
                    )))
                }
                Err(e) => {
                    self.record_icon_miss(pkg).await;
                    log::warn!("Failed to read extracted icon {:?}: {}", out_path, e);
                    Err(KmIconError::Failed(format!(
                        "Failed to read extracted icon: {}",
                        e
                    )))
                }
            },
            Ok(Ok(out)) => {
                self.record_icon_miss(pkg).await;
                let detail = cmd_error_detail(&out);
                log::warn!("IconExtractor failed for '{}': {}", pkg, detail);
                if detail.contains("NameNotFoundException")
                    || detail.contains("NotFoundException")
                    || detail.contains("No icon resource")
                {
                    Err(KmIconError::NotFound(format!(
                        "Icon not found for '{}'",
                        pkg
                    )))
                } else {
                    Err(KmIconError::Failed(format!(
                        "Icon extraction failed for '{}'",
                        pkg
                    )))
                }
            }
            Ok(Err(e)) => {
                self.record_icon_miss(pkg).await;
                log::warn!("Failed to run app_process64 for '{}': {}", pkg, e);
                Err(KmIconError::Failed(format!(
                    "Failed to invoke icon extractor: {}",
                    e
                )))
            }
            Err(_) => {
                self.record_icon_miss(pkg).await;
                log::warn!(
                    "IconExtractor timed out after {:?} for '{}'",
                    KM_ICON_TIMEOUT,
                    pkg
                );
                Err(KmIconError::Failed("Icon extraction timed out".into()))
            }
        }
    }

    pub async fn set_night_mode(&self, night: bool) {
        self.night_mode.store(night, Ordering::Relaxed);
        let mut se = Wifi::SensorEventIndication::new();
        let mut nm = Wifi::NightMode::new();
        nm.set_is_night(night);
        se.night_mode.push(nm);
        self.send_aa_message(AndroidAutoMessage::Sensor(se)).await;
    }

    async fn do_keyframe_toggle(&self) {
        self.video_paused.store(false, Ordering::Relaxed);
        self.video_stats.note_kf_toggle();
        self.send_aa_message(AndroidAutoMessage::VideoFocus(false))
            .await;
        tokio::time::sleep(Duration::from_millis(35)).await;
        self.send_aa_message(AndroidAutoMessage::VideoFocus(true))
            .await;
    }

    pub async fn request_keyframe(self: &Arc<Self>) {
        if let Some(ref direct) = self.direct {
            self.video_stats.kf_requests.fetch_add(1, Ordering::Relaxed);
            if direct.request_keyframe().await {
                self.video_paused.store(false, Ordering::Relaxed);
                self.video_stats.note_kf_toggle();
            } else {
                self.video_stats.kf_coalesced.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        self.request_keyframe_with_cooldown(KF_COOLDOWN_MS).await;
    }

    async fn request_keyframe_with_cooldown(self: &Arc<Self>, cooldown_ms: u64) {
        self.video_stats.kf_requests.fetch_add(1, Ordering::Relaxed);
        let now_ms = epoch_ms();
        let prev = self.last_kf_toggle_ms.load(Ordering::Acquire);
        // compare_exchange so concurrent callers (lag + new client) can't both toggle focus
        if now_ms.saturating_sub(prev) >= cooldown_ms
            && self
                .last_kf_toggle_ms
                .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            self.do_keyframe_toggle().await;
            return;
        }

        // Inside cooldown: coalesce and schedule a single deferred retry so a lagged client is
        // never stranded waiting for an IDR if no fresh IDR arrives in the meantime.
        self.video_stats.kf_coalesced.fetch_add(1, Ordering::Relaxed);
        let idr_now = self.video_stats.idr_rx.load(Ordering::Relaxed);
        self.kf_pending_idr_count.store(idr_now, Ordering::Release);
        if self.kf_deferred_scheduled.swap(true, Ordering::AcqRel) {
            return;
        }

        let st = self.clone();
        tokio::spawn(async move {
            let last = st.last_kf_toggle_ms.load(Ordering::Acquire);
            let elapsed = epoch_ms().saturating_sub(last);
            let wait_ms = cooldown_ms.saturating_sub(elapsed).max(20);
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;

            // Read target IDR count before clearing scheduled flag so concurrent requesters can re-arm.
            let target_idr = st.kf_pending_idr_count.load(Ordering::Acquire);
            st.kf_deferred_scheduled.store(false, Ordering::Release);

            // Skip toggle if a fresh IDR already arrived since the request or no viewers remain.
            if st.video_stats.idr_rx.load(Ordering::Relaxed) > target_idr {
                return;
            }
            if st.active_clients.load(Ordering::Relaxed) == 0
                || !st.video_ready.load(Ordering::Relaxed)
                || st.exit_requested.load(Ordering::Relaxed)
            {
                return;
            }

            let now = epoch_ms();
            let prev = st.last_kf_toggle_ms.load(Ordering::Acquire);
            if now.saturating_sub(prev) >= cooldown_ms
                && st
                    .last_kf_toggle_ms
                    .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                st.do_keyframe_toggle().await;
            }
        });
    }

    pub async fn resume_video_if_paused(&self) {
        if self.video_paused.swap(false, Ordering::Relaxed) {
            log::info!("Browser active -> resuming {} H.264 encoder", self.mode);
            {
                let mut cache = self.codec_cache.write().await;
                cache.gop_frames.clear();
                cache.gop_bytes = 0;
                cache.gop_complete = false;
            }
            if let Some(ref direct) = self.direct {
                direct.set_suspended(false).await;
            } else {
                self.send_aa_message(AndroidAutoMessage::VideoFocus(true))
                    .await;
            }
        }
    }

    /// Invalidate any pending idle-pause timer (call on every client connect).
    pub fn cancel_idle_pause(&self) {
        self.idle_gen.fetch_add(1, Ordering::AcqRel);
    }

    pub fn schedule_idle_pause(self: &Arc<Self>) {
        self.schedule_idle_pause_after(IDLE_PAUSE_DELAY);
    }

    pub fn schedule_idle_pause_after(self: &Arc<Self>, delay: Duration) {
        let generation = self.idle_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let st = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            // A newer connect/disconnect happened meanwhile -> this timer is stale.
            if st.idle_gen.load(Ordering::Acquire) != generation {
                return;
            }
            if st.active_clients.load(Ordering::Relaxed) == 0
                && st.video_ready.load(Ordering::Relaxed)
                && !st.video_paused.swap(true, Ordering::Relaxed)
            {
                log::info!("No browser clients -> pausing {} H.264 encoder to save heat/battery", st.mode);
                {
                    let mut cache = st.codec_cache.write().await;
                    cache.gop_frames.clear();
                    cache.gop_bytes = 0;
                    cache.gop_complete = false;
                }
                if let Some(ref direct) = st.direct {
                    direct.set_suspended(true).await;
                } else {
                    st.send_aa_message(AndroidAutoMessage::VideoFocus(false))
                        .await;
                }
            }
        });
    }

    /// Shared Annex-B H.264 ingest pipeline used by both Android Auto and Direct Apps Mode.
    pub async fn ingest_h264_frame(&self, data: Vec<u8>, timestamp: Option<u64>) {
        if data.is_empty() {
            return;
        }
        let ts = timestamp.unwrap_or_else(now_micros);
        self.frames_rx.fetch_add(1, Ordering::Relaxed);
        self.bytes_rx.fetch_add(data.len() as u64, Ordering::Relaxed);

        let info = inspect_annexb(&data);
        self.video_stats.record_rx(&info, data.len(), timestamp);

        if info.sps_nal.is_some() || info.pps_nal.is_some() {
            let mut cache = self.codec_cache.write().await;
            let mut params_changed = false;
            if let Some(sps) = info.sps_nal {
                if cache.sps.as_deref() != Some(sps.as_slice()) {
                    cache.sps = Some(sps);
                    params_changed = true;
                }
            }
            if let Some(pps) = info.pps_nal {
                if cache.pps.as_deref() != Some(pps.as_slice()) {
                    cache.pps = Some(pps);
                    params_changed = true;
                }
            }
            if let (Some(sps), Some(pps)) = (&cache.sps, &cache.pps) {
                if params_changed || cache.combined_pkt.is_none() {
                    let combined = combine_sps_pps(sps, pps);
                    let cfg_bytes = pack_video_packet(PKT_CONFIG, ts, &combined);
                    cache.combined_pkt = Some(cfg_bytes.clone());
                    // Force waiting for next IDR if codec params changed mid-stream
                    if params_changed {
                        cache.clear_gop();
                    }
                    let seq = self.video_seq.fetch_add(1, Ordering::Relaxed) + 1;
                    let _ = self.video_tx.send(VideoPacket {
                        seq,
                        kind: PKT_CONFIG,
                        bytes: cfg_bytes,
                        enqueued_at: Instant::now(),
                    });
                }
            }
        }

        if info.has_vcl {
            if info.is_idr {
                let bytes = if !info.has_sps || !info.has_pps {
                    let cache = self.codec_cache.read().await;
                    if let (Some(sps), Some(pps)) = (&cache.sps, &cache.pps) {
                        let mut merged = Vec::with_capacity(sps.len() + pps.len() + data.len());
                        merged.extend_from_slice(sps);
                        merged.extend_from_slice(pps);
                        merged.extend_from_slice(&data);
                        pack_video_packet(PKT_KEYFRAME, ts, &merged)
                    } else {
                        pack_video_packet(PKT_KEYFRAME, ts, &data)
                    }
                } else {
                    pack_video_packet(PKT_KEYFRAME, ts, &data)
                };
                let seq = self.video_seq.fetch_add(1, Ordering::Relaxed) + 1;
                let pkt = VideoPacket {
                    seq,
                    kind: PKT_KEYFRAME,
                    bytes,
                    enqueued_at: Instant::now(),
                };

                {
                    let mut cache = self.codec_cache.write().await;
                    cache.push_keyframe(pkt.clone());
                }
                let _ = self.video_tx.send(pkt);
            } else {
                let bytes = pack_video_packet(PKT_DELTA, ts, &data);
                let seq = self.video_seq.fetch_add(1, Ordering::Relaxed) + 1;
                let pkt = VideoPacket {
                    seq,
                    kind: PKT_DELTA,
                    bytes,
                    enqueued_at: Instant::now(),
                };
                {
                    let mut cache = self.codec_cache.write().await;
                    cache.push_delta(pkt.clone());
                }
                let _ = self.video_tx.send(pkt);
            }
        }
    }
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// Run a short shell utility with a hard timeout; the child is killed if it overruns.
async fn run_cmd_with_timeout(prog: &str, args: &[&str]) -> Option<std::process::Output> {
    let child = tokio::process::Command::new(prog)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(SHELL_CMD_TIMEOUT, child).await {
        Ok(Ok(out)) => Some(out),
        Ok(Err(e)) => {
            log::warn!("Failed to run `{}`: {}", prog, e);
            None
        }
        Err(_) => {
            log::warn!("`{} {}` timed out after {:?}", prog, args.join(" "), SHELL_CMD_TIMEOUT);
            None
        }
    }
}

fn cmd_error_detail(out: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !stderr.is_empty() {
        return stderr;
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !stdout.is_empty() {
        return stdout;
    }
    format!("exit status {:?}", out.status.code())
}

async fn km_launch_home(display_id: u32) -> Result<(), String> {
    let disp_str = display_id.to_string();
    let out = run_cmd_with_timeout(
        "cmd",
        &[
            "activity",
            "start",
            "--display",
            &disp_str,
            "-f",
            "0x10200000",
            "-n",
            KM_HOME_COMPONENT,
        ],
    )
    .await
    .ok_or_else(|| "Command timed out".to_string())?;
    if !out.status.success() {
        return Err(cmd_error_detail(&out));
    }
    Ok(())
}

/// Packages that must never be removed by `km_close` or listed as closable user apps.
pub fn is_protected_package(pkg: &str) -> bool {
    pkg == "com.koalamirror.launcher"
        || pkg == "com.koalamirror.auto"
        || pkg.starts_with("com.koalamirror.")
        || pkg == "com.google.android.projection.gearhead"
}

/// Strict validator for Android package names used in icon cache paths and `app_process64` args.
/// Requires length 3..=128, only `[A-Za-z0-9._]`, at least one `.`, no `..`, and no leading/trailing `.`.
pub fn is_valid_package(pkg: &str) -> bool {
    let len = pkg.len();
    if !(3..=128).contains(&len) {
        return false;
    }
    if !pkg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
    {
        return false;
    }
    pkg.contains('.') && !pkg.starts_with('.') && !pkg.ends_with('.') && !pkg.contains("..")
}

/// Strict validator for Android component names (`pkg/.Activity` or `pkg/full.Class`).
/// Rejects shell metacharacters, leading dashes, extra slashes, and malformed segments.
pub fn is_valid_component(comp: &str) -> bool {
    if comp.is_empty() || comp.len() > 256 {
        return false;
    }
    if !comp
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'$' | b'/'))
    {
        return false;
    }
    let Some((pkg, cls)) = comp.split_once('/') else {
        return false;
    };
    if cls.contains('/') {
        return false;
    }
    if pkg.is_empty()
        || !pkg.contains('.')
        || pkg.starts_with('.')
        || pkg.ends_with('.')
        || pkg.contains("..")
        || pkg.contains('$')
    {
        return false;
    }
    if cls.is_empty() || cls.ends_with('.') || cls.contains("..") {
        return false;
    }
    true
}

/// Derive a clean, zero-subprocess display label from an Android package name.
pub fn friendly_app_label(pkg: &str) -> String {
    match pkg {
        "com.google.android.youtube" => return "YouTube".into(),
        "com.google.android.apps.youtube.music" => return "YouTube Music".into(),
        "com.google.android.youtube.tv" => return "YouTube TV".into(),
        "app.revanced.android.youtube" => return "YouTube ReVanced".into(),
        "com.vanced.android.youtube" => return "YouTube Vanced".into(),
        "com.teamsmart.videomanager.tv"
        | "com.liskovsoft.smarttubetv"
        | "com.liskovsoft.smarttubetv.beta" => return "SmartTube".into(),
        "com.netflix.mediaclient" => return "Netflix".into(),
        "com.disney.disneyplus" => return "Disney+".into(),
        "com.amazon.avod.thirdpartyclient" => return "Prime Video".into(),
        "com.hbo.hbonow" | "com.wbd.stream" => return "Max".into(),
        "tv.twitch.android.app" => return "Twitch".into(),
        "com.plexapp.android" => return "Plex".into(),
        "com.jellyfin.mobile" => return "Jellyfin".into(),
        "com.stremio.one" => return "Stremio".into(),
        "org.videolan.vlc" => return "VLC".into(),
        "com.mxtech.videoplayer.ad" | "com.mxtech.videoplayer.pro" => return "MX Player".into(),
        "com.spotify.music" => return "Spotify".into(),
        "com.apple.android.music" => return "Apple Music".into(),
        "com.aspiro.tidal" => return "TIDAL".into(),
        "com.soundcloud.android" => return "SoundCloud".into(),
        "com.audible.application" => return "Audible".into(),
        "com.android.chrome" | "com.chrome.beta" | "com.chrome.dev" => return "Chrome".into(),
        "com.brave.browser" => return "Brave".into(),
        "org.mozilla.firefox" => return "Firefox".into(),
        "com.microsoft.emmx" => return "Edge".into(),
        "com.google.android.apps.maps" => return "Google Maps".into(),
        "com.waze" => return "Waze".into(),
        "com.whatsapp" => return "WhatsApp".into(),
        "org.telegram.messenger" | "org.telegram.messenger.web" => return "Telegram".into(),
        "com.discord" => return "Discord".into(),
        "com.instagram.android" => return "Instagram".into(),
        "com.zhiliaoapp.musically" | "com.ss.android.ugc.trill" => return "TikTok".into(),
        "com.twitter.android" => return "X".into(),
        "com.reddit.frontpage" => return "Reddit".into(),
        "com.facebook.katana" => return "Facebook".into(),
        "com.facebook.orca" => return "Messenger".into(),
        "com.google.android.gm" => return "Gmail".into(),
        "com.google.android.apps.photos" => return "Google Photos".into(),
        "com.android.settings" => return "Settings".into(),
        "com.android.vending" => return "Play Store".into(),
        "com.openai.chatgpt" => return "ChatGPT".into(),
        "com.google.android.apps.bard" => return "Gemini".into(),
        "com.tesla.tesla" | "com.teslamotors.tesla" => return "Tesla".into(),
        "com.abrp.app" | "com.iternio.abrpapp" => return "ABRP".into(),
        "com.plugshare.android" | "com.xatori.Plugshare" => return "PlugShare".into(),
        _ => {}
    }

    const GENERIC_SUFFIXES: &[&str] = &[
        "android", "app", "apps", "mobile", "client", "main", "web", "pro", "plus", "free",
        "lite", "beta", "release", "activity", "ui",
    ];
    const GENERIC_PREFIXES: &[&str] = &[
        "com", "org", "net", "io", "app", "tv", "me", "co", "de", "uk", "fr", "google", "android",
        "apps",
    ];

    let mut segs: Vec<&str> = pkg.split('.').filter(|s| !s.is_empty()).collect();
    while segs.len() > 1
        && segs
            .last()
            .is_some_and(|s| GENERIC_SUFFIXES.contains(&s.to_ascii_lowercase().as_str()))
    {
        segs.pop();
    }
    while segs.len() > 1
        && segs
            .first()
            .is_some_and(|s| GENERIC_PREFIXES.contains(&s.to_ascii_lowercase().as_str()))
    {
        segs.remove(0);
    }

    let raw = segs.last().copied().unwrap_or(pkg);
    let words: Vec<String> = raw
        .split(['_', '-'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        pkg.to_string()
    } else {
        words.join(" ")
    }
}

fn is_km_home_marker(line: &str) -> bool {
    line.contains("com.koalamirror.launcher/.ProjectionHomeActivity")
        || line.contains("com.koalamirror.launcher/com.koalamirror.launcher.ProjectionHomeActivity")
        || line.contains("com.koalamirror.launcher.ProjectionHomeActivity")
        || line.contains("com.koalamirror.launcher.projection")
}

fn is_km_home_component(comp: &str) -> bool {
    comp == KM_HOME_COMPONENT
        || comp == "com.koalamirror.launcher/com.koalamirror.launcher.ProjectionHomeActivity"
        || (comp.starts_with("com.koalamirror.launcher/") && comp.contains("ProjectionHomeActivity"))
}

/// Extract `(component, task_id, finishing)` from an `ActivityRecord{...}` substring.
fn parse_activity_record(line: &str) -> Option<(String, Option<u32>, bool)> {
    let start = line.find("ActivityRecord{")? + "ActivityRecord{".len();
    let rest = &line[start..];
    let body = match rest.find('}') {
        Some(end) => &rest[..end],
        None => rest,
    };
    let mut comp: Option<String> = None;
    let mut task_id: Option<u32> = None;
    let mut finishing = false;
    for tok in body.split_whitespace() {
        if comp.is_none() && is_valid_component(tok) {
            comp = Some(tok.to_string());
        } else if let Some(digits) = tok.strip_prefix('t') {
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                task_id = digits.parse::<u32>().ok();
            }
        } else if tok == "f" {
            finishing = true;
        }
    }
    comp.map(|c| (c, task_id, finishing))
}

#[derive(Default)]
struct ParsedTask {
    task_id: u32,
    affinity: Option<String>,
    intent_component: Option<String>,
    fallback_component: Option<String>,
    hist: Vec<(u32, String, bool)>, // (hist_index, component, finishing)
    mode: String,
    visible: bool,
}

impl ParsedTask {
    fn top_component(&self) -> Option<&str> {
        // Prefer highest Hist index that is not finishing; fall back to highest Hist, then resumed/intent.
        let best_active = self
            .hist
            .iter()
            .filter(|(_, _, fin)| !*fin)
            .max_by_key(|(idx, _, _)| *idx);
        if let Some((_, comp, _)) = best_active {
            return Some(comp.as_str());
        }
        if let Some((_, comp, _)) = self.hist.iter().max_by_key(|(idx, _, _)| *idx) {
            return Some(comp.as_str());
        }
        if let Some(ref comp) = self.fallback_component {
            return Some(comp.as_str());
        }
        self.intent_component.as_deref()
    }
}

#[derive(Default)]
struct ParsedDisplay {
    is_km: bool,
    home_task_id: Option<u32>,
    top_resumed_task_id: Option<u32>,
    resumed_task_ids: Vec<u32>,
    tasks: Vec<ParsedTask>,
}

fn parse_task_header(trimmed: &str) -> Option<ParsedTask> {
    if !trimmed.starts_with("* Task{") && !trimmed.starts_with("Task{") {
        return None;
    }
    let start = trimmed.find("Task{")? + "Task{".len();
    let rest = &trimmed[start..];
    let body = match rest.find('}') {
        Some(end) => &rest[..end],
        None => rest,
    };

    let mut task_id: Option<u32> = None;
    let mut affinity: Option<String> = None;
    let mut intent_component: Option<String> = None;
    let mut mode = String::from("fullscreen");
    let mut visible = false;

    for tok in body.split_whitespace() {
        if task_id.is_none() {
            if let Some(digits) = tok.strip_prefix('#') {
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    task_id = digits.parse::<u32>().ok();
                    continue;
                }
            }
        }
        if let Some(val) = tok.strip_prefix("A=") {
            let aff = match val.split_once(':') {
                Some((_, rhs)) => rhs,
                None => val,
            };
            if !aff.is_empty() {
                affinity = Some(aff.to_string());
            }
        } else if let Some(val) = tok.strip_prefix("I=") {
            if is_valid_component(val) {
                intent_component = Some(val.to_string());
            }
        } else if let Some(val) = tok.strip_prefix("mode=") {
            if !val.is_empty() {
                mode = val.to_string();
            }
        } else if tok == "visible=true" {
            visible = true;
        }
    }

    Some(ParsedTask {
        task_id: task_id?,
        affinity,
        intent_component,
        fallback_component: None,
        hist: Vec::new(),
        mode,
        visible,
    })
}

/// Parse `* Hist #0: ActivityRecord{...}` or `* Hist  #1: ActivityRecord{...}`.
fn parse_hist_line(trimmed: &str) -> Option<(u32, String, Option<u32>, bool)> {
    let rest = trimmed.strip_prefix("* ").unwrap_or(trimmed);
    let rest = rest.strip_prefix("Hist")?.trim_start();
    let rest = rest.strip_prefix('#')?;
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let hist_idx = rest[..digits_len].parse::<u32>().ok()?;
    let after_num = &rest[digits_len..];
    if !after_num.starts_with(':') {
        return None;
    }
    let (comp, rec_tid, fin) = parse_activity_record(after_num)?;
    Some((hist_idx, comp, rec_tid, fin))
}

/// Pure structured parser for `dumpsys activity activities` output across all non-zero displays.
pub fn parse_koalamirror_dumpsys(txt: &str) -> KmState {
    let mut displays: BTreeMap<u32, ParsedDisplay> = BTreeMap::new();
    let mut cur_disp: Option<(u32, usize)> = None;
    let mut cur_task_id: Option<u32> = None;

    for line in txt.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();

        if let Some(rest) = trimmed.strip_prefix("Display #") {
            let num_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(d) = num_str.parse::<u32>() {
                cur_disp = Some((d, indent));
                cur_task_id = None;
                if d != 0 {
                    displays.entry(d).or_default();
                }
                continue;
            }
        }

        let Some((d, disp_indent)) = cur_disp else {
            continue;
        };
        if indent <= disp_indent {
            cur_disp = None;
            cur_task_id = None;
            continue;
        }
        if d == 0 {
            continue;
        }

        let disp = displays.entry(d).or_default();
        if is_km_home_marker(trimmed) {
            disp.is_km = true;
        }

        if let Some(task) = parse_task_header(trimmed) {
            let tid = task.task_id;
            let is_home_task = task.affinity.as_deref().is_some_and(|a| {
                a == "com.koalamirror.launcher.projection" || a == "com.koalamirror.launcher"
            }) || task
                .intent_component
                .as_deref()
                .is_some_and(is_km_home_component);
            if is_home_task {
                disp.is_km = true;
                disp.home_task_id = Some(tid);
            }
            if let Some(existing) = disp.tasks.iter_mut().find(|t| t.task_id == tid) {
                existing.mode = task.mode;
                existing.visible = task.visible;
                if existing.affinity.is_none() {
                    existing.affinity = task.affinity;
                }
                if existing.intent_component.is_none() {
                    existing.intent_component = task.intent_component;
                }
            } else {
                disp.tasks.push(task);
            }
            cur_task_id = Some(tid);
            continue;
        }

        if let Some((hist_idx, comp, rec_tid, fin)) = parse_hist_line(trimmed) {
            let target_tid = rec_tid.or(cur_task_id);
            if is_km_home_component(&comp) {
                disp.is_km = true;
                if let Some(tid) = target_tid {
                    disp.home_task_id = Some(tid);
                }
            }
            if let Some(tid) = target_tid {
                if let Some(task) = disp.tasks.iter_mut().find(|t| t.task_id == tid) {
                    task.hist.push((hist_idx, comp, fin));
                }
            }
            continue;
        }

        if trimmed.starts_with("topResumedActivity=") {
            if let Some((comp, rec_tid, _)) = parse_activity_record(trimmed) {
                if is_km_home_component(&comp) {
                    disp.is_km = true;
                    if rec_tid.is_some() {
                        disp.home_task_id = rec_tid;
                    }
                }
                disp.top_resumed_task_id = rec_tid;
                if let Some(tid) = rec_tid {
                    if let Some(task) = disp.tasks.iter_mut().find(|t| t.task_id == tid) {
                        if task.fallback_component.is_none() {
                            task.fallback_component = Some(comp);
                        }
                    }
                }
            }
            continue;
        }

        if trimmed.starts_with("Resumed:")
            || trimmed.starts_with("ResumedActivity:")
            || trimmed.starts_with("mResumedActivity:")
        {
            if let Some((comp, rec_tid, _)) = parse_activity_record(trimmed) {
                if is_km_home_component(&comp) {
                    disp.is_km = true;
                    if disp.home_task_id.is_none() && rec_tid.is_some() {
                        disp.home_task_id = rec_tid;
                    }
                }
                if let Some(tid) = rec_tid {
                    if !disp.resumed_task_ids.contains(&tid) {
                        disp.resumed_task_ids.push(tid);
                    }
                    if let Some(task) = disp.tasks.iter_mut().find(|t| t.task_id == tid) {
                        if task.fallback_component.is_none() {
                            task.fallback_component = Some(comp);
                        }
                    }
                }
            }
        }
    }

    // Select the Koala Mirror virtual display (prefer one with home_task_id, then highest display_id).
    let Some((display_id, disp)) = displays
        .into_iter()
        .filter(|(_, d)| d.is_km)
        .max_by_key(|(id, d)| (d.home_task_id.is_some(), *id))
    else {
        return KmState::default();
    };

    let home_task_id = disp.home_task_id.or_else(|| {
        disp.tasks.iter().find_map(|t| {
            let pkg = t
                .top_component()
                .and_then(|c| c.split_once('/').map(|(p, _)| p))
                .or(t.affinity.as_deref());
            if pkg.is_some_and(|p| p == "com.koalamirror.launcher" || p == "com.koalamirror.launcher.projection") {
                Some(t.task_id)
            } else {
                None
            }
        })
    });

    let focused_task_id: Option<u32> = if disp.top_resumed_task_id.is_some() {
        disp.top_resumed_task_id
    } else if !disp.resumed_task_ids.is_empty() {
        // Under multi-resume (e.g. PiP + fullscreen app), prefer a non-pinned non-home resumed task.
        disp.resumed_task_ids
            .iter()
            .copied()
            .find(|tid| {
                Some(*tid) != home_task_id
                    && disp
                        .tasks
                        .iter()
                        .find(|t| t.task_id == *tid)
                        .is_some_and(|t| t.mode != "pinned")
            })
            .or_else(|| {
                home_task_id.filter(|hid| disp.resumed_task_ids.contains(hid))
            })
            .or_else(|| disp.resumed_task_ids.first().copied())
    } else {
        disp.tasks
            .iter()
            .find(|t| t.visible && t.mode != "pinned")
            .map(|t| t.task_id)
    };

    let mut apps = Vec::new();
    for task in &disp.tasks {
        if Some(task.task_id) == home_task_id {
            continue;
        }
        let Some(component) = task.top_component() else {
            continue;
        };
        let Some((pkg, _)) = component.split_once('/') else {
            continue;
        };
        if is_protected_package(pkg) {
            continue;
        }
        apps.push(KmAppInfo {
            task_id: task.task_id,
            package: pkg.to_string(),
            component: component.to_string(),
            label: friendly_app_label(pkg),
            mode: task.mode.clone(),
            visible: task.visible,
            focused: focused_task_id == Some(task.task_id),
            bounds: None,
        });
    }

    KmState {
        active: true,
        display_id: Some(display_id),
        home_task_id,
        apps,
    }
}

/// Inspect live Android activity stacks (bounded by [`SHELL_CMD_TIMEOUT`]) for Koala Mirror.
pub async fn inspect_koalamirror_display() -> KmState {
    let Some(out) = run_cmd_with_timeout("dumpsys", &["activity", "activities"]).await else {
        return KmState::default();
    };
    let txt = String::from_utf8_lossy(&out.stdout);
    parse_koalamirror_dumpsys(&txt)
}

fn pack_video_packet(kind: u8, timestamp_us: u64, payload: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(9 + payload.len());
    buf.put_u8(kind);
    buf.put_u64(timestamp_us);
    buf.put_slice(payload);
    buf.freeze()
}

struct TeslaHeadUnit {
    shared: Arc<SharedBridgeState>,
    video_cfg: VideoConfiguration,
    sensors: SensorInformation,
    input_cfg: InputConfiguration,
    rx_slot: Mutex<Option<mpsc::Receiver<SendableAndroidAutoMessage>>>,
    tx_direct: mpsc::Sender<SendableAndroidAutoMessage>,
}

impl TeslaHeadUnit {
    fn new(
        shared: Arc<SharedBridgeState>,
        layout: DisplayLayout,
    ) -> (Self, mpsc::Sender<SendableAndroidAutoMessage>) {
        let mut sensors = HashSet::new();
        sensors.insert(Wifi::sensor_type::Enum::DRIVING_STATUS);
        sensors.insert(Wifi::sensor_type::Enum::NIGHT_DATA);

        let video_cfg = VideoConfiguration {
            resolution: shared.preset.resolution_enum,
            fps: shared.preset.fps_enum,
            dpi: shared.preset.dpi,
            margin_width: layout.margin_w as u32,
            margin_height: layout.margin_h as u32,
        };

        let input_cfg = InputConfiguration {
            keycodes: vec![3, 4, 84, 85, 87, 88, 231],
            touchscreen: Some((layout.active_w, layout.active_h)),
        };

        let (tx, rx) = mpsc::channel(256);
        let hu = Self {
            shared,
            video_cfg,
            sensors: SensorInformation { sensors },
            input_cfg,
            rx_slot: Mutex::new(Some(rx)),
            tx_direct: tx.clone(),
        };
        (hu, tx)
    }
}

#[async_trait::async_trait]
impl AndroidAutoVideoChannelTrait for TeslaHeadUnit {
    async fn receive_video(&self, data: Vec<u8>, timestamp: Option<u64>) {
        self.shared.ingest_h264_frame(data, timestamp).await;
    }

    async fn setup_video(&self) -> Result<(), ()> {
        self.shared.video_ready.store(true, Ordering::Relaxed);
        self.shared.aa_connected.store(true, Ordering::Relaxed);
        let _ = self.shared.config_tx.send(self.shared.config_json().await);
        // AA started with no browser open (e.g. BT auto-start): pause the encoder once the
        // 6s handshake watchdog window has safely passed, to save heat & battery.
        if self.shared.active_clients.load(Ordering::Relaxed) == 0 {
            self.shared.schedule_idle_pause_after(Duration::from_secs(10));
        }
        log::info!(
            "AA video channel opened ({}x{} active={}x{} margins={}x{} @ {}fps, {}dpi)",
            self.shared.preset.width,
            self.shared.preset.height,
            self.input_cfg.touchscreen.map(|t| t.0).unwrap_or(0),
            self.input_cfg.touchscreen.map(|t| t.1).unwrap_or(0),
            self.video_cfg.margin_width,
            self.video_cfg.margin_height,
            self.shared.preset.fps,
            self.shared.preset.dpi
        );
        Ok(())
    }

    async fn teardown_video(&self) {
        log::info!("AA video channel torn down");
    }

    async fn wait_for_focus(&self) {}

    async fn set_focus(&self, focus: bool) {
        log::info!("AA video focus changed: {}", focus);
    }

    fn retrieve_video_configuration(&self) -> &VideoConfiguration {
        &self.video_cfg
    }
}

#[async_trait::async_trait]
impl AndroidAutoSensorTrait for TeslaHeadUnit {
    fn get_supported_sensors(&self) -> &SensorInformation {
        &self.sensors
    }

    async fn start_sensor(&self, stype: Wifi::sensor_type::Enum) -> Result<(), ()> {
        let mut ev = Wifi::SensorEventIndication::new();
        match stype {
            Wifi::sensor_type::Enum::DRIVING_STATUS => {
                let mut ds = Wifi::DrivingStatus::new();
                ds.set_status(Wifi::DrivingStatusEnum::UNRESTRICTED as i32);
                ev.driving_status.push(ds);
            }
            Wifi::sensor_type::Enum::NIGHT_DATA => {
                let mut nm = Wifi::NightMode::new();
                nm.set_is_night(self.shared.night_mode.load(Ordering::Relaxed));
                ev.night_mode.push(nm);
            }
            _ => return Err(()),
        }
        let msg = AndroidAutoMessage::Sensor(ev).sendable();
        self.tx_direct.send(msg).await.map_err(|_| ())?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl AndroidAutoAudioOutputTrait for TeslaHeadUnit {
    async fn open_output_channel(&self, _t: AudioChannelType) -> Result<(), ()> {
        Ok(())
    }
    async fn close_output_channel(&self, _t: AudioChannelType) -> Result<(), ()> {
        Ok(())
    }
    async fn receive_output_audio(&self, _t: AudioChannelType, _data: Vec<u8>) {}
    async fn start_output_audio(&self, _t: AudioChannelType) {}
    async fn stop_output_audio(&self, _t: AudioChannelType) {}
}

#[async_trait::async_trait]
impl AndroidAutoAudioInputTrait for TeslaHeadUnit {
    async fn open_input_channel(&self) -> Result<(), ()> {
        Ok(())
    }
    async fn close_input_channel(&self) -> Result<(), ()> {
        Ok(())
    }
    async fn start_input_audio(&self) {}
    async fn stop_input_audio(&self) {}
    async fn audio_input_ack(&self, _chan: u8, _ack: android_auto::Wifi::AVMediaAckIndication) {}
}

#[async_trait::async_trait]
impl AndroidAutoInputChannelTrait for TeslaHeadUnit {
    async fn binding_request(&self, _code: u32) -> Result<(), ()> {
        Ok(())
    }
    fn retrieve_input_configuration(&self) -> &InputConfiguration {
        &self.input_cfg
    }
}

#[async_trait::async_trait]
impl AndroidAutoMainTrait for TeslaHeadUnit {
    async fn connect(&self) {
        log::info!("Android Auto session connected");
        self.shared.aa_connected.store(true, Ordering::Relaxed);
    }

    async fn disconnect(&self) {
        log::info!("Android Auto session disconnected");
        self.shared.aa_connected.store(false, Ordering::Relaxed);
        let _ = self.shared.config_tx.send(self.shared.config_json().await);
    }

    async fn get_receiver(&self) -> Option<mpsc::Receiver<SendableAndroidAutoMessage>> {
        self.rx_slot.lock().await.take()
    }
}

pub async fn run_aa_connector(
    aa_addr: String,
    enable_audio_sinks: bool,
    left_hand: bool,
    hide_clock: bool,
    shared: Arc<SharedBridgeState>,
) {
    let config = AndroidAutoConfiguration {
        unit: HeadUnitInfo {
            name: "TeslaAA-KSU".into(),
            car_model: "Tesla".into(),
            car_year: "2025".into(),
            car_serial: "TESLAAKSU001".into(),
            left_hand,
            head_manufacturer: "Tesla".into(),
            head_model: "MCU3-Ryzen".into(),
            sw_build: "1".into(),
            sw_version: "0.1.0".into(),
            native_media: true,
            hide_clock: Some(hide_clock),
        },
        custom_certificate: None,
        enable_audio_sinks,
    };

    let mut conn_failures: u32 = 0;
    loop {
        let layout = *shared.layout.read().await;
        if conn_failures == 0 {
            log::info!(
                "Connecting to AA Head Unit Server at {} (active {}x{}, margins {}x{})...",
                aa_addr,
                layout.active_w,
                layout.active_h,
                layout.margin_w,
                layout.margin_h
            );
        }
        match tokio::net::TcpStream::connect(&aa_addr).await {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                conn_failures = 0;
                log::info!("TCP connected to AA Head Unit Server at {}", aa_addr);
                let (hu, cmd_tx) = TeslaHeadUnit::new(shared.clone(), layout);
                {
                    let mut guard = shared.aa_cmd_tx.write().await;
                    *guard = Some(cmd_tx);
                }
                let boxed: Box<dyn AndroidAutoMainTrait> = Box::new(hu);
                // Handshake watchdog: if AA doesn't deliver video frames within 6s of TCP connect,
                // exit with code 42 so ctl.sh supervisor resets DeveloperHeadUnitNetworkService cleanly.
                let start_frames = shared.frames_rx.load(Ordering::Relaxed);
                let wd_shared = shared.clone();
                let wd = tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(6)).await;
                    if wd_shared.frames_rx.load(Ordering::Relaxed) == start_frames {
                        log::error!("AA handshake timeout (no video frames in 6s) -> exiting (42) for clean AA reset");
                        wd_shared.request_exit(42, "handshake_timeout");
                    }
                });
                let res = android_auto::handle_tcp_client(stream, config.clone(), &boxed).await;
                wd.abort();
                log::warn!("AA TCP session ended: {:?}", res);
                shared.video_ready.store(false, Ordering::Relaxed);
                shared.aa_connected.store(false, Ordering::Relaxed);
                // A fresh AA session starts with a running encoder
                shared.video_paused.store(false, Ordering::Relaxed);
                {
                    let mut guard = shared.aa_cmd_tx.write().await;
                    *guard = None;
                }
                {
                    // New session = new encoder instance: drop GOP and stale parameter sets
                    let mut cache = shared.codec_cache.write().await;
                    cache.gop_frames.clear();
                    cache.gop_bytes = 0;
                    cache.gop_complete = false;
                    cache.sps = None;
                    cache.pps = None;
                    cache.combined_pkt = None;
                }
                let _ = shared.config_tx.send(shared.config_json().await);
                if shared.exit_requested.load(Ordering::Relaxed) {
                    return;
                }
            }
            Err(e) => {
                conn_failures += 1;
                if conn_failures == 6 {
                    log::warn!("AA port 5277 closed ({}) -> starting DeveloperHeadUnitNetworkService...", e);
                    let _ = run_cmd_with_timeout(
                        "am",
                        &[
                            "start-foreground-service",
                            "-n",
                            "com.google.android.projection.gearhead/com.google.android.projection.gearhead.companion.DeveloperHeadUnitNetworkService",
                        ],
                    )
                    .await;
                } else if conn_failures >= 18 {
                    log::error!("AA port 5277 still unavailable -> exiting (42) for full AA reset");
                    shared.request_exit(42, "aa_port_unavailable");
                    return;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_device_display24_youtube_pinned_fixture() {
        let dump = r#"
ACTIVITY MANAGER ACTIVITIES (dumpsys activity activities)
Display #0 (activities from top to bottom):
  * Task{11111 #100 type=home A=10001:com.android.launcher U=0 visible=true visibleRequested=true mode=fullscreen translucent=false sz=1}
    * Hist #0: ActivityRecord{aaa u0 com.android.launcher/.Launcher t100}
  Resumed: ActivityRecord{aaa u0 com.android.launcher/.Launcher t100}
Display #24 (activities from top to bottom):
  * Task{9dec11a #47554 type=standard A=10535:com.google.android.youtube U=0 visible=true visibleRequested=true mode=pinned translucent=false sz=1}
    * Hist #0: ActivityRecord{... com.google.android.youtube/.app.honeycomb.Shell$HomeActivity t47554}
  * Task{e8c1e1 #47549 type=standard A=10174:com.koalamirror.launcher.projection U=0 visible=true visibleRequested=true mode=fullscreen translucent=false sz=1}
    topResumedActivity=ActivityRecord{... com.koalamirror.launcher/.ProjectionHomeActivity t47549}
    Resumed: ActivityRecord{... com.koalamirror.launcher/.ProjectionHomeActivity t47549}

mFocusedApp=ActivityRecord{aaa u0 com.android.launcher/.Launcher t100}
"#;
        let state = parse_koalamirror_dumpsys(dump);
        assert!(state.active);
        assert_eq!(state.display_id, Some(24));
        assert_eq!(state.home_task_id, Some(47549));
        assert_eq!(state.apps.len(), 1);
        let yt = &state.apps[0];
        assert_eq!(yt.task_id, 47554);
        assert_eq!(yt.package, "com.google.android.youtube");
        assert_eq!(
            yt.component,
            "com.google.android.youtube/.app.honeycomb.Shell$HomeActivity"
        );
        assert_eq!(yt.label, "YouTube");
        assert_eq!(yt.mode, "pinned");
        assert!(yt.visible);
        assert!(!yt.focused);
    }

    #[test]
    fn parses_fullscreen_app_and_background_app_fixture() {
        let dump = r#"
Display #0 (activities from top to bottom):
  * Task{aa00 #1 type=home A=10001:com.android.launcher U=0 visible=true mode=fullscreen sz=1}
    * Hist  #0: ActivityRecord{111 u0 com.android.launcher/.Launcher t1}
Display #24 (activities from top to bottom):
  * Task{7aa123 #47560 type=standard A=10220:com.spotify.music U=0 visible=true visibleRequested=true mode=fullscreen translucent=false sz=3}
    * Hist  #2: ActivityRecord{f00d02 u0 com.spotify.music/.ClosingModalActivity t47560 f}}
    * Hist  #1: ActivityRecord{c0ffee u0 com.spotify.music/.NowPlayingActivity t47560}
    * Hist  #0: ActivityRecord{dead00 u0 com.spotify.music/.MainActivity t47560}
  * Task{9dec11a #47554 type=standard A=10535:com.google.android.youtube U=0 visible=false visibleRequested=false mode=fullscreen translucent=false sz=1}
    * Hist  #0: ActivityRecord{beef01 u0 com.google.android.youtube/.app.honeycomb.Shell$HomeActivity t47554}
  * Task{e8c1e1 #47549 type=standard A=10174:com.koalamirror.launcher.projection U=0 visible=false visibleRequested=false mode=fullscreen translucent=false sz=1}
    * Hist  #0: ActivityRecord{cafe01 u0 com.koalamirror.launcher/.ProjectionHomeActivity t47549}
  Resumed activities in task display areas (from top to bottom):
    Resumed: ActivityRecord{c0ffee u0 com.spotify.music/.NowPlayingActivity t47560}
  ResumedActivity: ActivityRecord{c0ffee u0 com.spotify.music/.NowPlayingActivity t47560}
"#;
        let state = parse_koalamirror_dumpsys(dump);
        assert!(state.active);
        assert_eq!(state.display_id, Some(24));
        assert_eq!(state.home_task_id, Some(47549));
        assert_eq!(state.apps.len(), 2);

        let sp = &state.apps[0];
        assert_eq!(sp.task_id, 47560);
        assert_eq!(sp.package, "com.spotify.music");
        // Skips finishing Hist #2 and picks top active Hist #1
        assert_eq!(sp.component, "com.spotify.music/.NowPlayingActivity");
        assert_eq!(sp.label, "Spotify");
        assert_eq!(sp.mode, "fullscreen");
        assert!(sp.visible);
        assert!(sp.focused);

        let yt = &state.apps[1];
        assert_eq!(yt.task_id, 47554);
        assert_eq!(yt.package, "com.google.android.youtube");
        assert_eq!(yt.mode, "fullscreen");
        assert!(!yt.visible);
        assert!(!yt.focused);
    }

    #[test]
    fn parses_km_home_only_and_inactive_and_ignores_display0() {
        let home_only = r#"
Display #24 (activities from top to bottom):
  * Task{e8c1e1 #47549 type=standard A=10174:com.koalamirror.launcher.projection U=0 visible=true mode=fullscreen sz=1}
    * Hist #0: ActivityRecord{cafe01 u0 com.koalamirror.launcher/.ProjectionHomeActivity t47549}
  Resumed: ActivityRecord{cafe01 u0 com.koalamirror.launcher/.ProjectionHomeActivity t47549}
"#;
        let st = parse_koalamirror_dumpsys(home_only);
        assert!(st.active);
        assert_eq!(st.display_id, Some(24));
        assert_eq!(st.home_task_id, Some(47549));
        assert!(st.apps.is_empty());

        let inactive = r#"
Display #0 (activities from top to bottom):
  * Task{111 #10 type=standard A=10174:com.koalamirror.launcher.projection U=0 visible=true mode=fullscreen sz=1}
    * Hist #0: ActivityRecord{aaa u0 com.koalamirror.launcher/.ProjectionHomeActivity t10}
Display #12 (activities from top to bottom):
  * Task{222 #20 type=standard A=10110:com.google.android.projection.gearhead U=0 visible=true mode=fullscreen sz=1}
    * Hist #0: ActivityRecord{bbb u0 com.google.android.projection.gearhead/.CarHomeActivity t20}
"#;
        let st2 = parse_koalamirror_dumpsys(inactive);
        assert!(!st2.active);
        assert_eq!(st2.display_id, None);
        assert_eq!(st2.home_task_id, None);
        assert!(st2.apps.is_empty());
    }

    #[test]
    fn filters_protected_packages_and_handles_multiresume_pip() {
        let dump = r#"
Display #19 (activities from top to bottom):
  * Task{a1 #501 type=standard A=10535:com.google.android.youtube U=0 visible=true mode=pinned sz=1}
    * Hist #0: ActivityRecord{11 u0 com.google.android.youtube/.WatchActivity t501}
  * Task{a2 #502 type=standard A=10540:com.netflix.mediaclient U=0 visible=true mode=fullscreen sz=1}
    * Hist #0: ActivityRecord{22 u0 com.netflix.mediaclient/.ui.launch.UIWebViewActivity t502}
  * Task{a3 #503 type=standard A=10174:com.koalamirror.auto U=0 visible=false mode=fullscreen sz=1}
    * Hist #0: ActivityRecord{33 u0 com.koalamirror.auto/.ServiceActivity t503}
  * Task{a4 #504 type=standard A=10110:com.google.android.projection.gearhead U=0 visible=false mode=fullscreen sz=1}
    * Hist #0: ActivityRecord{44 u0 com.google.android.projection.gearhead/.CarHomeActivity t504}
  * Task{a5 #500 type=standard A=10174:com.koalamirror.launcher.projection U=0 visible=false mode=fullscreen sz=1}
    * Hist #0: ActivityRecord{55 u0 com.koalamirror.launcher/.ProjectionHomeActivity t500}
  Resumed activities in task display areas (from top to bottom):
    Resumed: ActivityRecord{11 u0 com.google.android.youtube/.WatchActivity t501}
    Resumed: ActivityRecord{22 u0 com.netflix.mediaclient/.ui.launch.UIWebViewActivity t502}
"#;
        let st = parse_koalamirror_dumpsys(dump);
        assert!(st.active);
        assert_eq!(st.display_id, Some(19));
        assert_eq!(st.home_task_id, Some(500));
        assert_eq!(st.apps.len(), 2);
        assert_eq!(st.apps[0].package, "com.google.android.youtube");
        assert_eq!(st.apps[0].mode, "pinned");
        assert!(!st.apps[0].focused);
        assert_eq!(st.apps[1].package, "com.netflix.mediaclient");
        assert_eq!(st.apps[1].label, "Netflix");
        assert!(st.apps[1].focused);
    }

    #[test]
    fn component_and_protected_package_validation() {
        assert!(is_valid_component(
            "com.google.android.youtube/.app.honeycomb.Shell$HomeActivity"
        ));
        assert!(is_valid_component(
            "com.spotify.music/com.spotify.music.MainActivity"
        ));
        assert!(!is_valid_component(""));
        assert!(!is_valid_component("com.spotify.music"));
        assert!(!is_valid_component("com.spotify.music/"));
        assert!(!is_valid_component("/.MainActivity"));
        assert!(!is_valid_component("com.foo/.Bar;rm -rf /"));
        assert!(!is_valid_component("com.foo/.Bar$(id)"));
        assert!(!is_valid_component("--flag/Activity"));
        assert!(!is_valid_component("com.foo/a/b"));
        assert!(!is_valid_component("com..foo/.Bar"));

        assert!(is_protected_package("com.koalamirror.launcher"));
        assert!(is_protected_package("com.koalamirror.auto"));
        assert!(is_protected_package("com.koalamirror.extra"));
        assert!(is_protected_package("com.google.android.projection.gearhead"));
        assert!(!is_protected_package("com.google.android.youtube"));
        assert!(!is_protected_package("com.spotify.music"));
    }

    #[test]
    fn friendly_labels_work() {
        assert_eq!(friendly_app_label("com.google.android.youtube"), "YouTube");
        assert_eq!(friendly_app_label("com.spotify.music"), "Spotify");
        assert_eq!(
            friendly_app_label("com.example.podcast_player.android"),
            "Podcast Player"
        );
        assert_eq!(friendly_app_label("net.osmand.plus"), "Osmand");
    }

    #[tokio::test]
    async fn km_close_refuses_protected_and_focus_rejects_bad_component() {
        let preset = VideoPreset::from_params("1080p", 30, 200);
        let shared = SharedBridgeState::new(preset, None, "full".into(), false);

        for pkg in [
            "com.koalamirror.launcher",
            "com.koalamirror.auto",
            "com.koalamirror.custom",
            "com.google.android.projection.gearhead",
        ] {
            let err = shared.km_close(Some(47549), Some(pkg), None).await.unwrap_err();
            assert!(matches!(err, KmActionError::Forbidden(_)), "expected Forbidden for {}", pkg);
        }

        let err = shared
            .km_close(
                Some(47549),
                None,
                Some("com.koalamirror.launcher/.ProjectionHomeActivity"),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, KmActionError::Forbidden(_)));

        let err = shared
            .km_focus(Some("com.evil/.Act;reboot"), Some(1))
            .await
            .unwrap_err();
        assert!(matches!(err, KmActionError::BadRequest(_)));

        let err = shared.km_focus(Some("no_slash"), None).await.unwrap_err();
        assert!(matches!(err, KmActionError::BadRequest(_)));
    }

    #[test]
    fn validates_android_package_names() {
        assert!(is_valid_package("a.b"));
        assert!(is_valid_package("com.waze"));
        assert!(is_valid_package("com.google.android.youtube"));
        assert!(is_valid_package("com.brave.browser"));
        assert!(is_valid_package("com.example.foo_bar2"));
        assert!(is_valid_package(&format!("com.{}", "a".repeat(124)))); // exactly 128 bytes

        assert!(!is_valid_package(""));
        assert!(!is_valid_package("a."));
        assert!(!is_valid_package("ab"));
        assert!(!is_valid_package("nodotpkg"));
        assert!(!is_valid_package(".com.foo"));
        assert!(!is_valid_package("com.foo."));
        assert!(!is_valid_package("com..foo"));
        assert!(!is_valid_package("../etc/passwd"));
        assert!(!is_valid_package("com.foo/bar"));
        assert!(!is_valid_package("com.foo;rm"));
        assert!(!is_valid_package("com.foo-bar"));
        assert!(!is_valid_package("com.foo$bar"));
        assert!(!is_valid_package("com.foo bar"));
        assert!(!is_valid_package(&format!("com.{}", "a".repeat(125)))); // 129 bytes > 128
    }

    #[tokio::test]
    async fn km_icon_validates_caches_and_neg_caches() {
        let preset = VideoPreset::from_params("1080p", 30, 200);
        let shared = SharedBridgeState::new(preset, None, "full".into(), false);
        let dir = std::env::temp_dir().join(format!("taa-icon-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Invalid package -> BadRequest
        let err = shared
            .get_or_extract_km_icon_in("../evil", &dir, KM_ICON_DEX_PATH)
            .await
            .unwrap_err();
        assert!(matches!(err, KmIconError::BadRequest(_)));

        // Pre-populated valid cached PNG (> 64 bytes) -> fast-path Ok without subprocess
        let fake_png: Vec<u8> = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
            .into_iter()
            .chain(std::iter::repeat_n(0x42u8, 128))
            .collect();
        std::fs::write(dir.join("com.example.cached.png"), &fake_png).unwrap();
        let got = shared
            .get_or_extract_km_icon_in("com.example.cached", &dir, KM_ICON_DEX_PATH)
            .await
            .unwrap();
        assert_eq!(got, fake_png);

        // Negative cache hit -> immediate NotFound without spawning app_process64
        shared.record_icon_miss("com.example.missing").await;
        let err = shared
            .get_or_extract_km_icon_in("com.example.missing", &dir, KM_ICON_DEX_PATH)
            .await
            .unwrap_err();
        assert!(matches!(err, KmIconError::NotFound(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn video_fps_proto_enum_matches_wire_protocol() {
        use android_auto::protobuf::Enum as ProtoEnum;
        assert_eq!(Wifi::video_fps::Enum::NONE.value(), 0);
        assert_eq!(Wifi::video_fps::Enum::_60.value(), 1);
        assert_eq!(Wifi::video_fps::Enum::_30.value(), 2);
        assert_eq!(
            VideoPreset::from_params("1080p", 30, 200).fps_enum.value(),
            2
        );
        assert_eq!(
            VideoPreset::from_params("1080p", 60, 200).fps_enum.value(),
            1
        );
    }

    #[test]
    fn gop_cache_enforces_frame_and_512kib_caps() {
        let mk_pkt = |seq: u64, kind: u8, size: usize| VideoPacket {
            seq,
            kind,
            bytes: Bytes::from(vec![0u8; size]),
            enqueued_at: Instant::now(),
        };

        // Exceeding 512 KiB drops the incomplete GOP cleanly
        let mut cache = CodecCache::default();
        cache.push_keyframe(mk_pkt(1, PKT_KEYFRAME, 200 * 1024));
        assert!(cache.gop_complete);
        assert_eq!(cache.gop_frames.len(), 1);
        cache.push_delta(mk_pkt(2, PKT_DELTA, 312 * 1024));
        assert!(cache.gop_complete);
        assert_eq!(cache.gop_bytes, MAX_GOP_BYTES);
        cache.push_delta(mk_pkt(3, PKT_DELTA, 1));
        assert!(!cache.gop_complete);
        assert!(cache.gop_frames.is_empty());
        assert_eq!(cache.gop_bytes, 0);

        // Exceeding 180 frames drops the GOP cleanly
        cache.push_keyframe(mk_pkt(10, PKT_KEYFRAME, 64));
        for i in 1..MAX_GOP_FRAMES {
            cache.push_delta(mk_pkt(10 + i as u64, PKT_DELTA, 64));
        }
        assert!(cache.gop_complete);
        assert_eq!(cache.gop_frames.len(), MAX_GOP_FRAMES);
        cache.push_delta(mk_pkt(1000, PKT_DELTA, 64));
        assert!(!cache.gop_complete);
        assert!(cache.gop_frames.is_empty());

        // Oversized keyframe alone (> 512 KiB) is not cached as a burst GOP
        cache.push_keyframe(mk_pkt(2000, PKT_KEYFRAME, MAX_GOP_BYTES + 1));
        assert!(!cache.gop_complete);
        assert!(cache.gop_frames.is_empty());
    }

    #[tokio::test]
    async fn request_keyframe_coalesces_and_defers_unless_idr_arrives() {
        let preset = VideoPreset::from_params("1080p", 30, 200);

        // Phase 1: burst inside cooldown coalesces into ONE deferred toggle when no IDR arrives.
        let shared = SharedBridgeState::new(preset.clone(), None, "full".into(), false);
        shared.video_ready.store(true, Ordering::Relaxed);
        shared.active_clients.store(1, Ordering::Relaxed);
        let (tx, mut rx) = mpsc::channel(16);
        *shared.aa_cmd_tx.write().await = Some(tx);

        shared.request_keyframe_with_cooldown(120).await;
        assert_eq!(shared.video_stats.kf_requests.load(Ordering::Relaxed), 1);
        assert_eq!(shared.video_stats.kf_toggles.load(Ordering::Relaxed), 1);
        assert_eq!(shared.video_stats.kf_coalesced.load(Ordering::Relaxed), 0);

        shared.request_keyframe_with_cooldown(120).await;
        shared.request_keyframe_with_cooldown(120).await;
        assert_eq!(shared.video_stats.kf_requests.load(Ordering::Relaxed), 3);
        assert_eq!(shared.video_stats.kf_coalesced.load(Ordering::Relaxed), 2);
        assert_eq!(shared.video_stats.kf_toggles.load(Ordering::Relaxed), 1);

        tokio::time::sleep(Duration::from_millis(180)).await;
        assert_eq!(shared.video_stats.kf_toggles.load(Ordering::Relaxed), 2);

        let mut msg_count = 0;
        while rx.try_recv().is_ok() {
            msg_count += 1;
        }
        assert_eq!(msg_count, 4);

        // Phase 2: if a fresh IDR arrives before cooldown expires, deferred toggle is skipped.
        let shared2 = SharedBridgeState::new(preset, None, "full".into(), false);
        shared2.video_ready.store(true, Ordering::Relaxed);
        shared2.active_clients.store(1, Ordering::Relaxed);
        let (tx2, mut rx2) = mpsc::channel(16);
        *shared2.aa_cmd_tx.write().await = Some(tx2);

        shared2.request_keyframe_with_cooldown(120).await;
        assert_eq!(shared2.video_stats.kf_toggles.load(Ordering::Relaxed), 1);

        shared2.request_keyframe_with_cooldown(120).await;
        assert_eq!(shared2.video_stats.kf_coalesced.load(Ordering::Relaxed), 1);

        let idr_info = crate::h264::H264Info {
            is_idr: true,
            has_vcl: true,
            ..Default::default()
        };
        shared2.video_stats.record_rx(&idr_info, 1024, Some(1000));

        tokio::time::sleep(Duration::from_millis(180)).await;
        assert_eq!(shared2.video_stats.kf_toggles.load(Ordering::Relaxed), 1);

        let mut msg_count2 = 0;
        while rx2.try_recv().is_ok() {
            msg_count2 += 1;
        }
        assert_eq!(msg_count2, 2);
    }
}
