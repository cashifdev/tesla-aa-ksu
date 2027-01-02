#!/data/data/com.termux/files/usr/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="$ROOT/display-server/VirtualDisplayServer.java"
OUT_DEX="$ROOT/ksu-module/bin/VirtualDisplayServer.dex"
ANDROID_JAR="${ANDROID_JAR:-$HOME/android-sdk/platforms/android-36/android.jar}"

if [ ! -f "$ANDROID_JAR" ]; then
  ANDROID_JAR="$(find "$HOME/android-sdk/platforms" -maxdepth 2 -name android.jar 2>/dev/null | sort -V | tail -n 1 || true)"
fi
if [ ! -f "$ANDROID_JAR" ]; then
  echo "ERROR: android.jar not found (set ANDROID_JAR)" >&2
  exit 1
fi

TMPDIR_BUILD="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_BUILD"' EXIT

mkdir -p "$TMPDIR_BUILD/classes" "$TMPDIR_BUILD/dex" "$(dirname "$OUT_DEX")"

javac --release 11 -cp "$ANDROID_JAR" -d "$TMPDIR_BUILD/classes" "$SRC"
d8 --min-api 31 --lib "$ANDROID_JAR" --output "$TMPDIR_BUILD/dex" "$TMPDIR_BUILD/classes"/*.class

cp "$TMPDIR_BUILD/dex/classes.dex" "$OUT_DEX"
chmod 644 "$OUT_DEX"
echo "Built $OUT_DEX ($(wc -c < "$OUT_DEX") bytes)"
