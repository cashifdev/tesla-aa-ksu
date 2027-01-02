#!/system/bin/sh
MODDIR="${0%/*}"
if "$MODDIR/bin/ctl.sh" is-running; then
  echo "Stopping Direct Apps in Car..."
  "$MODDIR/bin/ctl.sh" stop
else
  echo "Starting Direct Apps in Car..."
  "$MODDIR/bin/ctl.sh" start
fi
"$MODDIR/bin/ctl.sh" status
