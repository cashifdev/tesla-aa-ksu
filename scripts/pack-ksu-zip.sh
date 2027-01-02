#!/data/data/com.termux/files/usr/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release/tesla-aa-daemon"
MOD="$ROOT/ksu-module"
OUT_ZIP="$ROOT/direct_apps_in_car-v0.3.0.zip"

if [ ! -x "$BIN" ]; then
  echo "ERROR: $BIN not found. Run 'cargo build --release' first." >&2
  exit 1
fi

mkdir -p "$MOD/bin"
cp "$BIN" "$MOD/bin/tesla-aa-daemon"
chmod 755 "$MOD/bin/tesla-aa-daemon" "$MOD/bin/ctl.sh" "$MOD/service.sh" "$MOD/action.sh"

python3 - "$MOD" "$OUT_ZIP" << 'EOF'
import os, sys, zipfile
src, dst = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(dst, "w", zipfile.ZIP_DEFLATED) as zf:
    for root, _, files in os.walk(src):
        for fn in sorted(files):
            full = os.path.join(root, fn)
            rel = os.path.relpath(full, src)
            zf.write(full, rel)
print("Packed:", dst, f"({os.path.getsize(dst)//1024} KB)")
EOF
