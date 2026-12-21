use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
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
use tokio::sync::{Mutex, RwLock, broadcast, mpsc};

use crate::h264::{combine_sps_pps, inspect_annexb};

pub const PKT_CONFIG: u8 = 0x01;
pub const PKT_KEYFRAME: u8 = 0x02;
pub const PKT_DELTA: u8 = 0x03;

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

#[derive(Default)]
pub struct CodecCache {
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub combined_pkt: Option<Bytes>,
    pub gop_frames: Vec<Bytes>,
    pub gop_bytes: usize,
    pub gop_complete: bool,
}

pub struct SharedBridgeState {
    pub preset: VideoPreset,
    pub viewport_file: Option<PathBuf>,
    pub screen_mode: String,
    pub layout: RwLock<DisplayLayout>,
    pub aa_connected: AtomicBool,
    pub video_ready: AtomicBool,
    pub frames_rx: AtomicU64,
    pub bytes_rx: AtomicU64,
    pub active_clients: AtomicU64,
    pub night_mode: AtomicBool,
    pub last_kf_toggle_ms: AtomicU64,
    pub codec_cache: RwLock<CodecCache>,
    pub video_tx: broadcast::Sender<Bytes>,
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
        let (video_tx, _) = broadcast::channel(128);
        let (config_tx, _) = broadcast::channel(16);
        Arc::new(Self {
            preset,
            viewport_file,
            screen_mode,
            layout: RwLock::new(initial_layout),
            aa_connected: AtomicBool::new(false),
            video_ready: AtomicBool::new(false),
            frames_rx: AtomicU64::new(0),
            bytes_rx: AtomicU64::new(0),
            active_clients: AtomicU64::new(0),
            night_mode: AtomicBool::new(night_mode),
            last_kf_toggle_ms: AtomicU64::new(0),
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
        })
        .to_string()
    }

    /// Auto-adapt Android Auto VideoConfig margins to match landscape Tesla browser viewport edge-to-edge.
    pub async fn update_viewport(&self, vw: u16, vh: u16) -> bool {
        // Ignore portrait viewports or when user explicitly locked 16:9 widescreen layout
        if self.screen_mode == "16_9" || vw < 480 || vh < 320 || vw <= vh {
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
                    let _ = std::fs::write(vf, json);
                }
            }
            // Exit cleanly so OS closes the AA TCP socket immediately and supervisor restarts us in <0.5s
            log::info!("Exiting cleanly for supervisor restart with new viewport margins");
            std::process::exit(0);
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
        for &(id, x, y) in pointers {
            let mut tl = Wifi::TouchLocation::new();
            tl.set_pointer_id(id);
            tl.set_x(x.min(layout.active_w as u32));
            tl.set_y(y.min(layout.active_h as u32));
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
        if now_ms.saturating_sub(prev) < 1200 {
            return;
        }
        self.last_kf_toggle_ms.store(now_ms, Ordering::Relaxed);

        self.send_aa_message(AndroidAutoMessage::VideoFocus(false))
            .await;
        tokio::time::sleep(Duration::from_millis(35)).await;
        self.send_aa_message(AndroidAutoMessage::VideoFocus(true))
            .await;
    }
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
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
            if let Some(sps) = info.sps_nal {
                cache.sps = Some(sps);
            }
            if let Some(pps) = info.pps_nal {
                cache.pps = Some(pps);
            }
            if let (Some(sps), Some(pps)) = (&cache.sps, &cache.pps) {
                let combined = combine_sps_pps(sps, pps);
                let cfg_pkt = pack_video_packet(PKT_CONFIG, ts, &combined);
                cache.combined_pkt = Some(cfg_pkt.clone());
                let _ = self.shared.video_tx.send(cfg_pkt);
            }
        }

        if info.has_vcl {
            if info.is_idr {
                let pkt = if !info.has_sps || !info.has_pps {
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

                {
                    let mut cache = self.shared.codec_cache.write().await;
                    cache.gop_frames.clear();
                    cache.gop_bytes = pkt.len();
                    cache.gop_frames.push(pkt.clone());
                    cache.gop_complete = true;
                }
                let _ = self.shared.video_tx.send(pkt);
            } else {
                let pkt = pack_video_packet(PKT_DELTA, ts, &data);
                {
                    let mut cache = self.shared.codec_cache.write().await;
                    if cache.gop_complete {
                        if cache.gop_frames.len() < 150
                            && cache.gop_bytes + pkt.len() <= 4 * 1024 * 1024
                        {
                            cache.gop_bytes += pkt.len();
                            cache.gop_frames.push(pkt.clone());
                        } else {
                            cache.gop_complete = false;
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

    loop {
        let layout = *shared.layout.read().await;
        log::info!(
            "Connecting to AA Head Unit Server at {} (active {}x{}, margins {}x{})...",
            aa_addr,
            layout.active_w,
            layout.active_h,
            layout.margin_w,
            layout.margin_h
        );
        match tokio::net::TcpStream::connect(&aa_addr).await {
            Ok(stream) => {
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
                        std::process::exit(42);
                    }
                });
                let res = android_auto::handle_tcp_client(stream, config.clone(), &boxed).await;
                wd.abort();
                log::warn!("AA TCP session ended: {:?}", res);
                shared.video_ready.store(false, Ordering::Relaxed);
                shared.aa_connected.store(false, Ordering::Relaxed);
                {
                    let mut guard = shared.aa_cmd_tx.write().await;
                    *guard = None;
                }
                {
                    let mut cache = shared.codec_cache.write().await;
                    cache.gop_frames.clear();
                    cache.gop_bytes = 0;
                    cache.gop_complete = false;
                }
            }
            Err(e) => {
                log::debug!("Waiting for AA Head Unit Server ({}): {}", aa_addr, e);
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}
