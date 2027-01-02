# Direct Apps in Car

Run **full Android apps and play videos** directly inside your car's Chromium browser — **from the same rooted Android phone**, with **no VPN**, **no second device**, and **no cloud streaming**.

Built as a native root **KernelSU** module (Rust + Android `VirtualDisplayServer` + hardware H.264 → WebCodecs). Tested on **Tesla AMD Ryzen** browser and compatible with Chromium-based in-car browsers that support WebCodecs.

> **Supports both Android 16 (SDK 36) and Android 17 (SDK 37).**  
> The `main` branch and `v0.3.0` release auto-detect your Android version at runtime. A frozen Android 16 baseline is also kept at branch [`android-16`](https://github.com/cashifdev/direct-apps-in-car/tree/android-16) / tag [`v0.2.0-android16`](https://github.com/cashifdev/direct-apps-in-car/releases/tag/v0.2.0-android16).

---

## Why Direct Apps Mode is the Main Highlight

This module includes two modes: **Direct Apps Mode (`MODE="apps"`, recommended)** and **Android Auto Mode (`MODE="aa"`, optional)**.

**Direct Apps Mode** skips Android Auto (`gearhead`) completely and renders installed apps onto a dedicated hardware-encoded virtual display streamed straight to the car browser:

- **Faster & snappier:** Zero Android Auto protocol/head-unit server overhead. Apps launch onto the car display directly via `VirtualDisplayServer` + `TCP_NODELAY` local bridge.
- **Much lower RAM & CPU than Android Auto:** Automatically stops `com.google.android.projection.gearhead` in Direct Apps Mode, reclaiming **~600 MB of background RAM** and freeing CPU cycles so your phone stays cooler and faster on long drives.
- **Watch videos & run ANY app on the same phone:** YouTube, Plex, IPTV, local video players, web browsers, navigation apps, messaging, utilities — everything runs natively on your phone and streams to the car browser over local hotspot Wi-Fi.
- **Hardware H.264 → WebCodecs (up to 60 FPS):** Encodes directly with Qualcomm hardware AVC (`c2.qti.avc.encoder`) and decodes in the car browser's hardware `VideoDecoder` with Annex-B framing, instant IDR sync, and idle encoder suspend when no browser tab is connected.
- **Real app dock & floating PiP windows:** Embedded launcher overlay with real extracted app icons, multi-touch injection, draggable/resizable freeform PiP windows (backed by `WindowContainerTransaction` + `resizeTask`), and per-task crisp DPI scaling.
- **Keep your phone screen off:** The virtual display runs in its own independent `DisplayGroup` with `ALWAYS_UNLOCKED` and a per-display wake lock — turn off or lock your phone and the car browser stays **ON and interactive**.
- **Zero Android VPN:** Uses kernel `iptables` NAT (`3.3.3.3:443 -> 127.0.0.1:8443`) so your existing WireGuard / AdGuard / VPN keeps working untouched.
- **Zero cloud streaming:** Uses a real **Let's Encrypt TLS certificate** (Cloudflare DNS-01) for your local domain while 100% of video and touch traffic stays local on your phone's hotspot.
- **Smart car automation:** Background Bluetooth watcher detects your car connection, auto-enables hotspot (respecting manual hotspot ownership and battery thermal protection), starts/stops the bridge with a configurable grace period, and includes a **KernelSU WebUI** for live status, mode switch, resolution, FPS, bitrate, DPI, dark mode, screen mode, and logs.

### Direct Apps Mode vs Android Auto Mode

| Feature | Direct Apps Mode (`MODE="apps"`) | Android Auto Mode (`MODE="aa"`) |
|---|---|---|
| **Speed / latency** | **Fastest** — direct virtual display → H.264 | Extra AAP TCP (`5277`) + `gearhead` hop |
| **Memory & CPU** | **Low** (`gearhead` force-stopped, ~600 MB saved) | Higher (`gearhead` projection services active) |
| **Video playback & full apps** | **Yes** — any installed Android app & video player | Limited to Android Auto-compatible apps |
| **Multi-touch & floating PiP** | **Yes** — native freeform windows + app dock | Standard AA layout |
| **Single phone, no second device** | **Yes** | **Yes** |
| **Phone screen off while streaming** | **Yes** (Android 16 & Android 17) | **Yes** |
| **No VPN / local-only hotspot** | **Yes** | **Yes** |

---

## Android 16 vs Android 17 Compatibility

| Android Version | Virtual Display Backend | Phone Screen Off | `VD_FLAG_SECURE` | Notes |
|---|---|---|---|---|
| **Android 16 (SDK 36)** | `DisplayManager.createVirtualDisplay` (`uid=0`, `OWN_DISPLAY_GROUP`) | Keeps running (`group >= 1`) | Enabled | Frozen baseline: branch `android-16` / tag `v0.2.0-android16` |
| **Android 17 (SDK 37)** | `VirtualDeviceManager` (`com.android.shell` CDM `APP_STREAMING`, `uid=2000`, `LOCK_STATE_ALWAYS_UNLOCKED`, `365d` timeout) | Keeps running (`group >= 1`) | Skipped (no `CAPTURE_SECURE_VIDEO_OUTPUT` on `uid=2000`) | Fixes Android 17 `separate_timeouts=true` forcing standalone virtual displays into `DisplayGroup 0` |

### Why Android 17 Needed a Fix
On Android 17 (SDK 37), the `com.android.server.display.feature.flags.separate_timeouts` flag is enabled by default. In `LogicalDisplayMapper` / `DisplayGroupAllocator`, standalone virtual displays created with `VIRTUAL_DISPLAY_FLAG_OWN_DISPLAY_GROUP` are placed into **`DisplayGroup 0`** (coupled to the physical phone screen), causing the car browser stream to go blank whenever the phone screen turns off.

In `v0.3.0`, `VirtualDisplayServer` automatically switches to **`VirtualDeviceManager`** on SDK 37+ (omitting `VD_FLAG_OWN_DISPLAY_GROUP` so `LogicalDisplayMapper` takes the `isDeviceDisplayGroup` branch and allocates an independent `DisplayGroup >= 1`), and cleans up the virtual display safely before releasing the encoder/surface.

- **Android 16 note:** On SDK < 37, `VirtualDisplayServer` takes the original `uid=0` `DisplayManager` path with full `VD_FLAG_SECURE` support — zero behavior regression on Android 16.
- **Android 17 `VD_FLAG_SECURE` tradeoff:** Because `com.android.shell` (`uid=2000`) does not hold `CAPTURE_SECURE_VIDEO_OUTPUT`, DRM-protected or banking/password `FLAG_SECURE` screens may render black. Normal apps (YouTube, maps, browsers, media players, etc.) work smoothly.
- **Android 17 Bluetooth MAC redaction:** `ctl.sh` now matches both full hex MACs and redacted `XX:XX:XX:XX:AA:BB` addresses in `dumpsys bluetooth_manager`.
- **Reboot stale-PID fix:** `ctl.sh` validates `/proc/<pid>/cmdline` for the daemon, supervisor, and BT watcher so stale PID files after reboot cannot block auto-start.

---

## Quick Start

1. **Requirements:** Rooted Android 16 or 17 device with **KernelSU** (or compatible root manager with WebUI), hardware AVC encoder, and a domain managed on Cloudflare for local HTTPS TLS certs.
2. **Flash module:** Download the latest release zip from [Releases](https://github.com/cashifdev/direct-apps-in-car/releases) (`v0.3.0` supports both Android 16 & 17; `v0.2.0-android16` is the frozen Android 16 release) and flash it in KernelSU Manager.
3. **DNS + TLS cert (one-time):** Point your subdomain (e.g. `car.example.com`) `A` record to `3.3.3.3` and issue a Let's Encrypt cert via Cloudflare DNS-01 using [`scripts/setup-cf-tls.sh`](scripts/setup-cf-tls.sh). Certs are stored at `/data/adb/tesla_aa_ksu/certs/{fullchain,privkey}.pem`.
4. **Configure:** Open **Direct Apps in Car** in KernelSU WebUI, set your domain, select **Direct Apps Mode**, adjust resolution/FPS/bitrate/DPI, and set your car's Bluetooth name match.
5. **Drive:** When your phone connects to your car's Bluetooth, the watcher auto-enables hotspot, sets up `iptables` NAT, and launches the server. Connect your car to the phone's hotspot and open `https://<your-domain>` in the car browser.

> **Existing users upgrading from `tesla-aa-ksu`:** The internal module ID (`tesla_aa_ksu`) and persistent data directory (`/data/adb/tesla_aa_ksu`) are intentionally preserved so your existing `config.env`, TLS certificates, and cached icons keep working seamlessly.

---

## Repository Layout

- `src/` — Rust daemon (`direct_bridge.rs`, `aa_bridge.rs`, `main.rs`, `h264.rs`, `video_stats.rs`, `phone_health.rs`)
- `display-server/VirtualDisplayServer.java` — Root/VDM virtual display + `MediaCodec` H.264 encoder + touch/key/PiP server (Android 16 & 17)
- `hotspot-ctl/` & `icon-tool/` — Native Java helpers for hotspot control and app icon extraction
- `web/index.html` — Embedded in-car browser WebCodecs player, app dock, floating PiP & multi-touch UI
- `ksu-module/` — KernelSU module files (`module.prop`, `service.sh`, `action.sh`, `customize.sh`, `bin/ctl.sh`, `webroot/index.html`)
- `scripts/` — `build-display-server.sh`, `setup-cf-tls.sh`, `pack-ksu-zip.sh`

## Building from Source

```bash
# Build VirtualDisplayServer.dex (requires javac + d8 + Android SDK platform jar)
./scripts/build-display-server.sh

# Build Rust daemon (aarch64-linux-android / Termux)
cargo build --release

# Pack flashable KernelSU zip
./scripts/pack-ksu-zip.sh
```

## Disclaimer

This is an independent open-source project and is **not affiliated with, endorsed by, or sponsored by Tesla, Inc., Google LLC, or any vehicle manufacturer**. Brand and product names (such as Tesla, Android, Android Auto, KernelSU) are mentioned solely to describe compatibility. Use responsibly and follow local laws — only watch video while parked.
