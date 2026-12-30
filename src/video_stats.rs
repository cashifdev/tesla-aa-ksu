//! Lock-free video pipeline telemetry (all counters are relaxed atomics: zero contention on
//! the AA receive path). Exposed via `/api/status` (`video`), the WS heartbeat, and a
//! non-spammy 10s log line that is only emitted while frames are actually flowing.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::h264::H264Info;

pub fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Default)]
pub struct VideoStats {
    // --- AA -> bridge (one count per AA media message) ---
    pub msgs_rx: AtomicU64,
    pub bytes_rx: AtomicU64,
    pub idr_rx: AtomicU64,
    pub delta_rx: AtomicU64,
    /// SPS/PPS-only messages (codec config, no slice data)
    pub cfg_rx: AtomicU64,
    /// Messages with neither slices nor parameter sets (SEI/AUD-only or non-Annex-B garbage)
    pub non_vcl_rx: AtomicU64,
    /// Messages that arrived without an AA timestamp (AV_MEDIA_INDICATION)
    pub ts_missing_rx: AtomicU64,
    pub last_ts_raw: AtomicU64,
    /// Raw delta between consecutive AA timestamps (reveals the unit: ~33333 = us @30fps)
    pub last_ts_delta: AtomicU64,
    pub last_idr_epoch_ms: AtomicU64,
    // --- keyframe (VideoFocus toggle) machinery ---
    pub kf_requests: AtomicU64,
    pub kf_coalesced: AtomicU64,
    pub kf_toggles: AtomicU64,
    pub last_kf_toggle_epoch_ms: AtomicU64,
    /// Time from the last VideoFocus toggle to the IDR it produced
    pub last_idr_latency_ms: AtomicU64,
    // --- bridge -> browsers ---
    pub ws_lag_events: AtomicU64,
    pub ws_lagged_frames: AtomicU64,
    /// Deltas skipped because they were too old (bufferbloat recovery)
    pub ws_stale_recoveries: AtomicU64,
    /// Deltas skipped while a client was waiting for a clean IDR
    pub ws_gate_skips: AtomicU64,
    pub ws_send_timeouts: AtomicU64,
    pub ws_gop_bursts: AtomicU64,
    // --- rolling rates (updated by the 10s telemetry task) ---
    pub rate_msgs_x10: AtomicU64,
    pub rate_kbps: AtomicU64,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct VideoStatsSnapshot {
    pub msgs_rx: u64,
    pub idr_rx: u64,
    pub delta_rx: u64,
    pub cfg_rx: u64,
    pub non_vcl_rx: u64,
    pub ts_missing_rx: u64,
    pub last_ts_delta: u64,
    pub last_idr_age_ms: Option<u64>,
    pub last_idr_latency_ms: u64,
    pub kf_requests: u64,
    pub kf_coalesced: u64,
    pub kf_toggles: u64,
    pub ws_lag_events: u64,
    pub ws_lagged_frames: u64,
    pub ws_stale_recoveries: u64,
    pub ws_gate_skips: u64,
    pub ws_send_timeouts: u64,
    pub ws_gop_bursts: u64,
    pub rx_fps: f64,
    pub rx_kbps: u64,
}

/// Counter values at the start of the current telemetry window.
#[derive(Default, Debug, Clone, Copy)]
pub struct Window {
    msgs: u64,
    bytes: u64,
    idr: u64,
    delta: u64,
    cfg: u64,
    other: u64,
    stale: u64,
    lag: u64,
    timeouts: u64,
    toggles: u64,
}

impl VideoStats {
    /// Classify and count one AA media message.
    pub fn record_rx(&self, info: &H264Info, len: usize, ts: Option<u64>) {
        self.msgs_rx.fetch_add(1, Relaxed);
        self.bytes_rx.fetch_add(len as u64, Relaxed);
        match ts {
            Some(t) => {
                let prev = self.last_ts_raw.swap(t, Relaxed);
                if prev != 0 && t > prev {
                    self.last_ts_delta.store(t - prev, Relaxed);
                }
            }
            None => {
                self.ts_missing_rx.fetch_add(1, Relaxed);
            }
        }
        if info.has_vcl {
            if info.is_idr {
                self.idr_rx.fetch_add(1, Relaxed);
                let now = epoch_ms();
                self.last_idr_epoch_ms.store(now, Relaxed);
                let toggle = self.last_kf_toggle_epoch_ms.load(Relaxed);
                if toggle != 0 && now >= toggle {
                    self.last_idr_latency_ms.store(now - toggle, Relaxed);
                    // Only measure the first IDR after each toggle
                    self.last_kf_toggle_epoch_ms.store(0, Relaxed);
                }
            } else {
                self.delta_rx.fetch_add(1, Relaxed);
            }
        } else if info.has_sps || info.has_pps {
            self.cfg_rx.fetch_add(1, Relaxed);
        } else {
            self.non_vcl_rx.fetch_add(1, Relaxed);
        }
    }

    pub fn note_kf_toggle(&self) {
        self.kf_toggles.fetch_add(1, Relaxed);
        self.last_kf_toggle_epoch_ms.store(epoch_ms(), Relaxed);
    }

    pub fn last_idr_age_ms(&self) -> Option<u64> {
        match self.last_idr_epoch_ms.load(Relaxed) {
            0 => None,
            t => Some(epoch_ms().saturating_sub(t)),
        }
    }

    pub fn snapshot(&self) -> VideoStatsSnapshot {
        VideoStatsSnapshot {
            msgs_rx: self.msgs_rx.load(Relaxed),
            idr_rx: self.idr_rx.load(Relaxed),
            delta_rx: self.delta_rx.load(Relaxed),
            cfg_rx: self.cfg_rx.load(Relaxed),
            non_vcl_rx: self.non_vcl_rx.load(Relaxed),
            ts_missing_rx: self.ts_missing_rx.load(Relaxed),
            last_ts_delta: self.last_ts_delta.load(Relaxed),
            last_idr_age_ms: self.last_idr_age_ms(),
            last_idr_latency_ms: self.last_idr_latency_ms.load(Relaxed),
            kf_requests: self.kf_requests.load(Relaxed),
            kf_coalesced: self.kf_coalesced.load(Relaxed),
            kf_toggles: self.kf_toggles.load(Relaxed),
            ws_lag_events: self.ws_lag_events.load(Relaxed),
            ws_lagged_frames: self.ws_lagged_frames.load(Relaxed),
            ws_stale_recoveries: self.ws_stale_recoveries.load(Relaxed),
            ws_gate_skips: self.ws_gate_skips.load(Relaxed),
            ws_send_timeouts: self.ws_send_timeouts.load(Relaxed),
            ws_gop_bursts: self.ws_gop_bursts.load(Relaxed),
            rx_fps: self.rate_msgs_x10.load(Relaxed) as f64 / 10.0,
            rx_kbps: self.rate_kbps.load(Relaxed),
        }
    }

    /// Compact camelCase summary for the browser heartbeat.
    pub fn brief_json(&self) -> serde_json::Value {
        serde_json::json!({
            "rxFps": self.rate_msgs_x10.load(Relaxed) as f64 / 10.0,
            "rxKbps": self.rate_kbps.load(Relaxed),
            "idrAgeMs": self.last_idr_age_ms(),
            "idrLatencyMs": self.last_idr_latency_ms.load(Relaxed),
            "kfToggles": self.kf_toggles.load(Relaxed),
            "staleRecoveries": self.ws_stale_recoveries.load(Relaxed),
            "lagEvents": self.ws_lag_events.load(Relaxed),
            "sendTimeouts": self.ws_send_timeouts.load(Relaxed),
        })
    }

    fn current(&self) -> Window {
        Window {
            msgs: self.msgs_rx.load(Relaxed),
            bytes: self.bytes_rx.load(Relaxed),
            idr: self.idr_rx.load(Relaxed),
            delta: self.delta_rx.load(Relaxed),
            cfg: self.cfg_rx.load(Relaxed),
            other: self.non_vcl_rx.load(Relaxed),
            stale: self.ws_stale_recoveries.load(Relaxed),
            lag: self.ws_lag_events.load(Relaxed),
            timeouts: self.ws_send_timeouts.load(Relaxed),
            toggles: self.kf_toggles.load(Relaxed),
        }
    }

    /// Close the current window: update rolling rates and return a log line if any media
    /// flowed (silent while idle/paused, so the log never fills up with zeros).
    pub fn roll_window(&self, prev: &mut Window, secs: f64, clients: u64) -> Option<String> {
        let cur = self.current();
        let d = |a: u64, b: u64| a.saturating_sub(b);
        let msgs = d(cur.msgs, prev.msgs);
        let bytes = d(cur.bytes, prev.bytes);
        let secs = secs.max(0.001);
        let fps = msgs as f64 / secs;
        let kbps = ((bytes as f64 * 8.0) / 1000.0 / secs).round() as u64;
        self.rate_msgs_x10.store((fps * 10.0).round() as u64, Relaxed);
        self.rate_kbps.store(kbps, Relaxed);
        let line = (msgs > 0).then(|| {
            format!(
                "Video {:.0}s: {:.1} msg/s (idr {}, delta {}, cfg {}, other {}), {:.2} Mbps, last IDR {}, ts_delta {}, clients {}, kf_toggles +{}, stale_recov +{}, lag +{}, send_timeouts +{}",
                secs,
                fps,
                d(cur.idr, prev.idr),
                d(cur.delta, prev.delta),
                d(cur.cfg, prev.cfg),
                d(cur.other, prev.other),
                kbps as f64 / 1000.0,
                self.last_idr_age_ms()
                    .map(|a| format!("{:.1}s ago", a as f64 / 1000.0))
                    .unwrap_or_else(|| "never".into()),
                self.last_ts_delta.load(Relaxed),
                clients,
                d(cur.toggles, prev.toggles),
                d(cur.stale, prev.stale),
                d(cur.lag, prev.lag),
                d(cur.timeouts, prev.timeouts),
            )
        });
        *prev = cur;
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(vcl: bool, idr: bool, sps: bool) -> H264Info {
        H264Info {
            has_sps: sps,
            has_pps: sps,
            is_idr: idr,
            has_vcl: vcl,
            ..Default::default()
        }
    }

    #[test]
    fn classifies_every_message_kind() {
        let s = VideoStats::default();
        s.record_rx(&info(true, true, true), 100, Some(1_000));
        s.record_rx(&info(true, false, false), 10, Some(34_333));
        s.record_rx(&info(false, false, true), 20, None);
        s.record_rx(&info(false, false, false), 5, Some(67_666));
        let snap = s.snapshot();
        assert_eq!((snap.idr_rx, snap.delta_rx, snap.cfg_rx, snap.non_vcl_rx), (1, 1, 1, 1));
        assert_eq!(snap.msgs_rx, 4);
        assert_eq!(snap.ts_missing_rx, 1);
        assert_eq!(snap.last_ts_delta, 33_333);
        assert!(snap.last_idr_age_ms.is_some());
    }

    #[test]
    fn measures_idr_latency_once_per_toggle() {
        let s = VideoStats::default();
        s.note_kf_toggle();
        s.record_rx(&info(true, true, false), 1, None);
        assert_eq!(s.last_kf_toggle_epoch_ms.load(Relaxed), 0);
        assert!(s.last_idr_latency_ms.load(Relaxed) < 1_000);
        assert_eq!(s.kf_toggles.load(Relaxed), 1);
    }

    #[test]
    fn window_is_silent_when_idle_and_reports_rates_when_active() {
        let s = VideoStats::default();
        let mut w = Window::default();
        assert!(s.roll_window(&mut w, 10.0, 0).is_none());
        for _ in 0..300 {
            s.record_rx(&info(true, false, false), 1250, None);
        }
        let line = s.roll_window(&mut w, 10.0, 1).expect("active window logs");
        assert!(line.contains("30.0 msg/s"), "{line}");
        assert_eq!(s.snapshot().rx_fps, 30.0);
        assert_eq!(s.snapshot().rx_kbps, 300);
        // Next window with no traffic: silent again and rates drop to zero
        assert!(s.roll_window(&mut w, 10.0, 1).is_none());
        assert_eq!(s.snapshot().rx_fps, 0.0);
    }
}
