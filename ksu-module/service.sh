#!/system/bin/sh
MODDIR="${0%/*}"
DATA_DIR="/data/adb/tesla_aa_ksu"
CFG="$DATA_DIR/config.env"

# Wait for boot completion
until [ "$(getprop sys.boot_completed)" = "1" ]; do
  sleep 2
done
sleep 6

[ -f "$CFG" ] && . "$CFG"

if [ "${AUTO_START:-0}" = "1" ]; then
  "$MODDIR/bin/ctl.sh" start
fi

# Start detached Tesla Bluetooth auto-trigger watcher
"$MODDIR/bin/ctl.sh" watch-start
