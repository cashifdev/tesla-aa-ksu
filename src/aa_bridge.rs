use std::{
    collections::HashSet,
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

use crate::h264::{combine_sps_pps, inspect_annexb};

pub const PKT_CONFIG: u8 = 0x01;
pub const PKT_KEYFRAME: u8 = 0x02;
pub const PKT_DELTA: u8 = 0x03;

/// Max time we allow `dumpsys` / `am` to run for Smart Home before giving up.
const SHELL_CMD_TIMEOUT: Duration = Duration::from_millis(1500);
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

pub struct SharedBridgeState {
    pub started_at: Instant,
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
    pub active_clients: AtomicU64,
    pub night_mode: AtomicBool,
    pub last_kf_toggle_ms: AtomicU64,
    /// Bumped on every client connect/disconnect so stale idle-pause timers become no-ops.
    pub idle_gen: AtomicU64,
    /// Prevents overlapping Smart Home lookups when the button is tapped repeatedly.
    pub smart_home_busy: AtomicBool,
    pub exit_requested: AtomicBool,
    /// Set to `Some(code)` to trigger a graceful HTTPS shutdown followed by `exit(code)`.
    pub exit_tx: watch::Sender<Option<i32>>,
    pub codec_cache: RwLock<CodecCache>,
    pub video_tx: broadcast::Sender<VideoPacket>,
    pub config_tx: broadcast::Sender<String>,
    pub aa_cmd_tx: RwLock<Option<mpsc::Sender<SendableAndroidAutoMessage>>>,
}

impl SharedBridgeState {
    pub fn new(
        preset: VideoPreset,
        viewport_file: Option<PathBuf>,
        screen_mode: String,
        night_mode: bool,
    ) -> Arc<Self> {
        let mut initial_layout = DisplayLayout::native(&preset);
        if screen_mode != "16_9" {
            if let Some(ref vf) = viewport_file {
                if let Ok(txt) = std::fs::read_to_string(vf) {
                    if let Ok(sv) = serde_json::from_str::<SavedViewport>(&txt) {
                        initial_layout = DisplayLayout::from_viewport(&preset, sv.w, sv.h);
                        log::info!(
                            "Loaded saved Tesla viewport {}x{} -> active {}x{} (margins {}x{})",
                            sv.w,
                            sv.h,
                            initial_layout.active_w,
                            initial_layout.active_h,
                            initial_layout.margin_w,
                            initial_layout.margin_h
                        );
                    }
                }
            }
        }
        let (video_tx, _) = broadcast::channel(256);
        let (config_tx, _) = broadcast::channel(16);
        let (exit_tx, _) = watch::channel(None);
        Arc::new(Self {
            started_at: Instant::now(),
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
            active_clients: AtomicU64::new(0),
            night_mode: AtomicBool::new(night_mode),
            last_kf_toggle_ms: AtomicU64::new(0),
            idle_gen: AtomicU64::new(0),
            smart_home_busy: AtomicBool::new(false),
            exit_requested: AtomicBool::new(false),
            exit_tx,
            codec_cache: RwLock::new(CodecCache::default()),
            video_tx,
            config_tx,
            aa_cmd_tx: RwLock::new(None),
        })
    }

    pub async fn config_json(&self) -> String {
        let l = *self.layout.read().await;
        serde_json::json!({
            "type": "config",
            "width": l.width,
            "height": l.height,
            "marginW": l.margin_w,
            "marginH": l.margin_h,
            "activeW": l.active_w,
            "activeH": l.active_h,
            "screenMode": self.screen_mode,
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
            "aaConnected": self.aa_connected.load(Ordering::Relaxed),
            "videoReady": self.video_ready.load(Ordering::Relaxed),
            "videoPaused": self.video_paused.load(Ordering::Relaxed),
            "nightMode": self.night_mode.load(Ordering::Relaxed),
            "clients": self.active_clients.load(Ordering::Relaxed),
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

    /// Auto-adapt Android Auto VideoConfig margins to match landscape Tesla browser viewport edge-to-edge.
    pub async fn update_viewport(&self, vw: u16, vh: u16) -> bool {
        // Ignore portrait / absurd viewports or when user explicitly locked 16:9 widescreen layout
        if self.screen_mode == "16_9"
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
        let next = DisplayLayout::from_viewport(&self.preset, vw, vh);
        let changed = {
            let mut cur = self.layout.write().await;
            let dw = cur.margin_w.abs_diff(next.margin_w);
            let dh = cur.margin_h.abs_diff(next.margin_h);
            if dw <= 8 && dh <= 8 {
                false
            } else {
                *cur = next;
                true
            }
        };

        if changed {
            log::info!(
                "Adapting AA display to Tesla viewport {}x{} -> active {}x{} (margins {}x{})",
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
            // Exit cleanly so OS closes the AA TCP socket immediately and supervisor restarts us quickly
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
        let touch_action = match action {
            0 => Wifi::touch_action::Enum::PRESS,
            1 => Wifi::touch_action::Enum::RELEASE,
            2 => Wifi::touch_action::Enum::DRAG,
            5 => Wifi::touch_action::Enum::POINTER_DOWN,
            6 => Wifi::touch_action::Enum::POINTER_UP,
            _ => return,
        };
        let layout = *self.layout.read().await;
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

    /// Smart Home: if an app is open inside Koala Mirror's virtual display, bring Koala Mirror's
    /// ProjectionHomeActivity to front on that display; otherwise send standard AA KEYCODE_HOME (3).
    ///
    /// Never stalls: `dumpsys`/`am` are bounded by [`SHELL_CMD_TIMEOUT`] and overlapping
    /// taps are coalesced while a lookup is in flight.
    pub async fn smart_home(&self) {
        if self.smart_home_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(km_disp) = find_koalamirror_app_display().await {
            log::info!(
                "Smart Home -> returning to Koala Mirror Home on virtual display #{}",
                km_disp
            );
            let disp_str = km_disp.to_string();
            let launched = run_cmd_with_timeout(
                "am",
                &[
                    "start",
                    "--display",
                    &disp_str,
                    "-f",
                    "0x10200000",
                    "-n",
                    "com.koalamirror.launcher/.ProjectionHomeActivity",
                ],
            )
            .await
            .is_some_and(|o| o.status.success());
            if launched {
                self.smart_home_busy.store(false, Ordering::Release);
                return;
            }
            log::warn!("Smart Home: Koala Mirror launch failed/timed out -> falling back to AA HOME");
        }
        self.send_keycode(3).await;
        self.smart_home_busy.store(false, Ordering::Release);
    }

    pub async fn set_night_mode(&self, night: bool) {
        self.night_mode.store(night, Ordering::Relaxed);
        let mut se = Wifi::SensorEventIndication::new();
        let mut nm = Wifi::NightMode::new();
        nm.set_is_night(night);
        se.night_mode.push(nm);
        self.send_aa_message(AndroidAutoMessage::Sensor(se)).await;
    }

    pub async fn request_keyframe(&self) {
        let now_ms = now_micros() / 1000;
        let prev = self.last_kf_toggle_ms.load(Ordering::Relaxed);
        // compare_exchange so concurrent callers (lag + new client) can't both toggle focus
        if now_ms.saturating_sub(prev) < 1200
            || self
                .last_kf_toggle_ms
                .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
        {
            return;
        }

        self.video_paused.store(false, Ordering::Relaxed);
        self.send_aa_message(AndroidAutoMessage::VideoFocus(false))
            .await;
        tokio::time::sleep(Duration::from_millis(35)).await;
        self.send_aa_message(AndroidAutoMessage::VideoFocus(true))
            .await;
    }

    pub async fn resume_video_if_paused(&self) {
        if self.video_paused.swap(false, Ordering::Relaxed) {
            log::info!("Browser active -> resuming Android Auto H.264 encoder");
            {
                let mut cache = self.codec_cache.write().await;
                cache.gop_frames.clear();
                cache.gop_bytes = 0;
                cache.gop_complete = false;
            }
            self.send_aa_message(AndroidAutoMessage::VideoFocus(true))
                .await;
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
                log::info!("No browser clients -> pausing Android Auto H.264 encoder to save heat/battery");
                {
                    let mut cache = st.codec_cache.write().await;
                    cache.gop_frames.clear();
                    cache.gop_bytes = 0;
                    cache.gop_complete = false;
                }
                st.send_aa_message(AndroidAutoMessage::VideoFocus(false))
                    .await;
            }
        });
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

async fn find_koalamirror_app_display() -> Option<u32> {
    let out = run_cmd_with_timeout("dumpsys", &["activity", "activities"]).await?;
    let txt = String::from_utf8_lossy(&out.stdout);
    let mut cur_disp: Option<u32> = None;
    let mut km_disp: Option<u32> = None;
    let mut resumed_is_km_home = false;

    for line in txt.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Display #") {
            let num_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            cur_disp = num_str.parse::<u32>().ok();
            continue;
        }
        if let Some(d) = cur_disp {
            if d == 0 {
                continue;
            }
            if (trimmed.starts_with("Resumed:") || trimmed.starts_with("topResumedActivity="))
                && trimmed.contains("ProjectionHomeActivity")
            {
                km_disp = Some(d);
                resumed_is_km_home = true;
            }
            if trimmed.contains("com.koalamirror.launcher/.ProjectionHomeActivity")
                || trimmed.contains("com.koalamirror.launcher.ProjectionHomeActivity")
            {
                if km_disp != Some(d) {
                    km_disp = Some(d);
                }
            }
        }
    }

    match (km_disp, resumed_is_km_home) {
        (Some(d), false) => Some(d),
        _ => None,
    }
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
        if data.is_empty() {
            return;
        }
        let ts = timestamp.unwrap_or_else(now_micros);
        self.shared.frames_rx.fetch_add(1, Ordering::Relaxed);
        self.shared
            .bytes_rx
            .fetch_add(data.len() as u64, Ordering::Relaxed);

        let info = inspect_annexb(&data);

        if info.sps_nal.is_some() || info.pps_nal.is_some() {
            let mut cache = self.shared.codec_cache.write().await;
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
                        cache.gop_frames.clear();
                        cache.gop_bytes = 0;
                        cache.gop_complete = false;
                    }
                    let seq = self.shared.video_seq.fetch_add(1, Ordering::Relaxed) + 1;
                    let _ = self.shared.video_tx.send(VideoPacket {
                        seq,
                        kind: PKT_CONFIG,
                        bytes: cfg_bytes,
                    });
                }
            }
        }

        if info.has_vcl {
            if info.is_idr {
                let bytes = if !info.has_sps || !info.has_pps {
                    let cache = self.shared.codec_cache.read().await;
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
                let seq = self.shared.video_seq.fetch_add(1, Ordering::Relaxed) + 1;
                let pkt = VideoPacket {
                    seq,
                    kind: PKT_KEYFRAME,
                    bytes,
                };

                {
                    let mut cache = self.shared.codec_cache.write().await;
                    cache.gop_frames.clear();
                    cache.gop_bytes = pkt.bytes.len();
                    cache.gop_frames.push(pkt.clone());
                    cache.gop_complete = true;
                }
                let _ = self.shared.video_tx.send(pkt);
            } else {
                let bytes = pack_video_packet(PKT_DELTA, ts, &data);
                let seq = self.shared.video_seq.fetch_add(1, Ordering::Relaxed) + 1;
                let pkt = VideoPacket {
                    seq,
                    kind: PKT_DELTA,
                    bytes,
                };
                {
                    let mut cache = self.shared.codec_cache.write().await;
                    if cache.gop_complete {
                        if cache.gop_frames.len() < 180
                            && cache.gop_bytes + pkt.bytes.len() <= 6 * 1024 * 1024
                        {
                            cache.gop_bytes += pkt.bytes.len();
                            cache.gop_frames.push(pkt.clone());
                        } else {
                            cache.gop_complete = false;
                            cache.gop_frames.clear();
                            cache.gop_bytes = 0;
                        }
                    }
                }
                let _ = self.shared.video_tx.send(pkt);
            }
        }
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
