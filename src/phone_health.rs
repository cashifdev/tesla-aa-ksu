//! Lightweight, fork-free phone thermal & battery health reader.
//!
//! Scans `/sys/class/thermal/thermal_zone*/type` ONCE on first use to locate CPU (`cpuss-0`)
//! and skin (`skin-msm-therm` / `skin`) sensors, then reads `/sys/class/power_supply/battery/*`,
//! `/proc/loadavg`, and the cached thermal paths directly with a short 2.5s in-memory cache so
//! `/api/status` and 5s WS heartbeats incur near-zero overhead and zero subprocess forks.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use serde::Serialize;

const THERMAL_ROOT: &str = "/sys/class/thermal";
const BAT_TEMP_PATH: &str = "/sys/class/power_supply/battery/temp";
const BAT_CAP_PATH: &str = "/sys/class/power_supply/battery/capacity";
const BAT_STATUS_PATH: &str = "/sys/class/power_supply/battery/status";
const LOADAVG_PATH: &str = "/proc/loadavg";
const SAMPLE_CACHE_TTL: Duration = Duration::from_millis(2500);

#[derive(Debug, Default)]
struct ThermalPaths {
    cpu_temp: Option<PathBuf>,
    skin_temp: Option<PathBuf>,
}

static THERMAL_PATHS: OnceLock<ThermalPaths> = OnceLock::new();

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct PhoneHealthSnapshot {
    pub bat_temp_c: Option<f32>,
    pub bat_level: Option<u8>,
    pub bat_status: Option<String>,
    pub cpu_temp_c: Option<f32>,
    pub skin_temp_c: Option<f32>,
    pub load_1m: Option<f32>,
    pub load_5m: Option<f32>,
    pub health_level: &'static str,
}

/// Cached reader safe to share across async handlers and WS heartbeats.
#[derive(Default)]
pub struct PhoneHealthReader {
    cached: Mutex<Option<(Instant, PhoneHealthSnapshot)>>,
}

impl PhoneHealthReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a fresh or recently cached (<= 2.5s) snapshot of phone battery, thermals, and load.
    pub fn snapshot(&self) -> PhoneHealthSnapshot {
        if let Ok(guard) = self.cached.lock() {
            if let Some((ts, ref snap)) = *guard {
                if ts.elapsed() < SAMPLE_CACHE_TTL {
                    return snap.clone();
                }
            }
        }

        let snap = sample_live();
        if let Ok(mut guard) = self.cached.lock() {
            *guard = Some((Instant::now(), snap.clone()));
        }
        snap
    }

    /// Compact camelCase JSON for the 5s WebSocket heartbeat (zero extra browser polling).
    pub fn brief_json(&self) -> serde_json::Value {
        let s = self.snapshot();
        serde_json::json!({
            "batTempC": s.bat_temp_c,
            "batLevel": s.bat_level,
            "batStatus": s.bat_status,
            "cpuTempC": s.cpu_temp_c,
            "skinTempC": s.skin_temp_c,
            "load1m": s.load_1m,
            "load5m": s.load_5m,
            "health": s.health_level,
        })
    }
}

/// Parse an Android sysfs temperature reading into degrees Celsius (rounded to 0.1°C).
///
/// Handles millidegrees (`58400` -> `58.4`), tenths of °C (`388` -> `38.8`, e.g. OnePlus battery),
/// and direct °C (`38.5`). Rejects out-of-range sentinel readings outside `-40..=150°C`.
pub fn parse_temp_c(raw: &str) -> Option<f32> {
    let v: f64 = raw.trim().parse().ok()?;
    if !v.is_finite() {
        return None;
    }
    let abs = v.abs();
    let c = if abs > 1000.0 {
        v / 1000.0
    } else if abs > 100.0 {
        v / 10.0
    } else {
        v
    };
    if !(-40.0..=150.0).contains(&c) {
        return None;
    }
    Some(((c * 10.0).round() / 10.0) as f32)
}

/// Parse `(load_1m, load_5m)` from `/proc/loadavg` (e.g. `"1.42 1.18 0.95 2/1234 5678"`).
pub fn parse_loadavg(raw: &str) -> (Option<f32>, Option<f32>) {
    let mut parts = raw.split_whitespace();
    let parse_one = |s: Option<&str>| -> Option<f32> {
        let v: f32 = s?.parse().ok()?;
        if !v.is_finite() || v < 0.0 {
            return None;
        }
        Some((v * 100.0).round() / 100.0)
    };
    (parse_one(parts.next()), parse_one(parts.next()))
}

/// Compute overall thermal health band (`"ok"` | `"warm"` | `"hot"`).
pub fn compute_health_level(
    bat_temp_c: Option<f32>,
    cpu_temp_c: Option<f32>,
    skin_temp_c: Option<f32>,
) -> &'static str {
    let hot = bat_temp_c.is_some_and(|t| t >= 43.0)
        || cpu_temp_c.is_some_and(|t| t >= 82.0)
        || skin_temp_c.is_some_and(|t| t >= 52.0);
    if hot {
        return "hot";
    }
    let warm = bat_temp_c.is_some_and(|t| t >= 40.0)
        || cpu_temp_c.is_some_and(|t| t >= 72.0)
        || skin_temp_c.is_some_and(|t| t >= 48.0);
    if warm {
        return "warm";
    }
    "ok"
}

fn discover_thermal_paths(root: &Path) -> ThermalPaths {
    let mut cpu_exact: Option<PathBuf> = None;
    let mut cpu_fallback: Option<PathBuf> = None;
    let mut skin_exact: Option<PathBuf> = None;
    let mut skin_fallback: Option<PathBuf> = None;

    let Ok(entries) = fs::read_dir(root) else {
        return ThermalPaths::default();
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("thermal_zone") {
            continue;
        }
        let zone_dir = entry.path();
        let Ok(raw_type) = fs::read_to_string(zone_dir.join("type")) else {
            continue;
        };
        let ztype = raw_type.trim();
        let ztype_lc = ztype.to_ascii_lowercase();
        let temp_path = zone_dir.join("temp");

        if cpu_exact.is_none() {
            if ztype == "cpuss-0" {
                cpu_exact = Some(temp_path.clone());
            } else if cpu_fallback.is_none()
                && (ztype_lc.starts_with("cpuss")
                    || ztype_lc == "cpu-0-0"
                    || ztype_lc == "cpu0-gold-usr"
                    || ztype_lc == "cpu0")
            {
                cpu_fallback = Some(temp_path.clone());
            }
        }

        if skin_exact.is_none() {
            if ztype == "skin-msm-therm" {
                skin_exact = Some(temp_path);
            } else if skin_fallback.is_none() && ztype_lc.contains("skin") {
                skin_fallback = Some(temp_path);
            }
        }
    }

    ThermalPaths {
        cpu_temp: cpu_exact.or(cpu_fallback),
        skin_temp: skin_exact.or(skin_fallback),
    }
}

fn thermal_paths() -> &'static ThermalPaths {
    THERMAL_PATHS.get_or_init(|| discover_thermal_paths(Path::new(THERMAL_ROOT)))
}

fn read_temp_file(path: &Path) -> Option<f32> {
    let raw = fs::read_to_string(path).ok()?;
    parse_temp_c(&raw)
}

fn sample_live() -> PhoneHealthSnapshot {
    let paths = thermal_paths();
    let bat_temp_c = read_temp_file(Path::new(BAT_TEMP_PATH));
    let bat_level = fs::read_to_string(BAT_CAP_PATH)
        .ok()
        .and_then(|s| s.trim().parse::<u8>().ok())
        .map(|v| v.min(100));
    let bat_status = fs::read_to_string(BAT_STATUS_PATH)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let cpu_temp_c = paths.cpu_temp.as_deref().and_then(read_temp_file);
    let skin_temp_c = paths.skin_temp.as_deref().and_then(read_temp_file);
    let (load_1m, load_5m) = fs::read_to_string(LOADAVG_PATH)
        .ok()
        .map(|s| parse_loadavg(&s))
        .unwrap_or((None, None));
    let health_level = compute_health_level(bat_temp_c, cpu_temp_c, skin_temp_c);

    PhoneHealthSnapshot {
        bat_temp_c,
        bat_level,
        bat_status,
        cpu_temp_c,
        skin_temp_c,
        load_1m,
        load_5m,
        health_level,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tenths_millidegrees_and_direct_celsius() {
        assert_eq!(parse_temp_c("388\n"), Some(38.8));
        assert_eq!(parse_temp_c("58400"), Some(58.4));
        assert_eq!(parse_temp_c("41250\n"), Some(41.3));
        assert_eq!(parse_temp_c("37.5"), Some(37.5));
        assert_eq!(parse_temp_c("0"), Some(0.0));
        assert_eq!(parse_temp_c("-5000"), Some(-5.0));
        assert_eq!(parse_temp_c("-273000"), None);
        assert_eq!(parse_temp_c("999999"), None);
        assert_eq!(parse_temp_c(""), None);
        assert_eq!(parse_temp_c("invalid"), None);
    }

    #[test]
    fn parses_proc_loadavg_values() {
        assert_eq!(
            parse_loadavg("1.42 1.18 0.95 2/1450 28412\n"),
            (Some(1.42), Some(1.18))
        );
        assert_eq!(parse_loadavg("0.05 0.1234"), (Some(0.05), Some(0.12)));
        assert_eq!(parse_loadavg("bad 0.50"), (None, Some(0.5)));
        assert_eq!(parse_loadavg(""), (None, None));
    }

    #[test]
    fn computes_thermal_health_thresholds() {
        assert_eq!(compute_health_level(None, None, None), "ok");
        assert_eq!(compute_health_level(Some(39.9), Some(71.9), Some(47.9)), "ok");

        // Warm thresholds
        assert_eq!(compute_health_level(Some(40.0), Some(60.0), Some(40.0)), "warm");
        assert_eq!(compute_health_level(Some(36.0), Some(72.0), Some(40.0)), "warm");
        assert_eq!(compute_health_level(Some(36.0), Some(60.0), Some(48.0)), "warm");

        // Hot thresholds override warm
        assert_eq!(compute_health_level(Some(43.0), Some(60.0), Some(40.0)), "hot");
        assert_eq!(compute_health_level(Some(36.0), Some(82.0), Some(40.0)), "hot");
        assert_eq!(compute_health_level(Some(36.0), Some(60.0), Some(52.0)), "hot");
    }

    #[test]
    fn discovers_cpuss0_and_skin_thermal_zones() {
        let dir = std::env::temp_dir().join(format!("taa-therm-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("thermal_zone0")).unwrap();
        fs::create_dir_all(dir.join("thermal_zone1")).unwrap();
        fs::create_dir_all(dir.join("thermal_zone2")).unwrap();
        fs::write(dir.join("thermal_zone0/type"), "cpuss-1\n").unwrap();
        fs::write(dir.join("thermal_zone1/type"), "cpuss-0\n").unwrap();
        fs::write(dir.join("thermal_zone2/type"), "skin-msm-therm\n").unwrap();

        let paths = discover_thermal_paths(&dir);
        assert_eq!(paths.cpu_temp, Some(dir.join("thermal_zone1/temp")));
        assert_eq!(paths.skin_temp, Some(dir.join("thermal_zone2/temp")));
        let _ = fs::remove_dir_all(&dir);
    }
}
