# Tesla Android Auto (KernelSU Module)

Native root **Android Auto → Tesla AMD Ryzen** HTTPS/WebCodecs bridge built specifically for rooted Android phones with **KernelSU**.

## Why KernelSU instead of TaaDa?
- **Zero Android VPN:** Uses kernel `iptables` NAT (`3.3.3.3:443 -> 127.0.0.1:8443`) so your existing VPN (WireGuard/AdGuard/etc.) keeps working and packet latency stays minimal.
- **Zero Cloud Streaming:** `aa.example.com` uses a real **Let's Encrypt TLS certificate** (DNS-01 via Cloudflare), while all video/touch traffic stays 100% local over your phone's hotspot.
- **AMD Ryzen WebCodecs:** Streams raw hardware-encoded H.264 Annex-B frames from Android Auto directly into Chromium's hardware `VideoDecoder` (up to 60 FPS) with multi-touch support.
- **Root Automation:** Automatically starts Android Auto's `DeveloperHeadUnitNetworkService` (`127.0.0.1:5277`) without manually tapping Version 10 times, and watches Tesla Bluetooth connections in the background.
- **KernelSU WebUI:** Control Start/Stop, resolution, FPS, DPI, Bluetooth auto-start, and view live logs directly inside KernelSU Manager.

## Layout
- `src/` — Rust daemon (`tesla-aa-daemon`) bridging AAP TCP (`5277`) ↔ HTTPS/WSS (`8443`)
- `web/index.html` — Embedded Tesla browser WebCodecs player + multi-touch bridge
- `ksu-module/` — KernelSU module (`module.prop`, `service.sh`, `action.sh`, `bin/ctl.sh`, `webroot/index.html`)
- `scripts/setup-cf-tls.sh` — Sets Cloudflare `A` record (`aa.example.com -> 3.3.3.3`) and issues/installs Let's Encrypt TLS certs to `/data/adb/tesla_aa_ksu/certs/`
- `scripts/pack-ksu-zip.sh` — Builds flashable `tesla_aa_ksu-v0.1.0.zip`

## Persistent Data on Device
- Config: `/data/adb/tesla_aa_ksu/config.env`
- TLS Certs: `/data/adb/tesla_aa_ksu/certs/{fullchain,privkey}.pem`
- Logs: `/data/adb/tesla_aa_ksu/logs/daemon.log`
