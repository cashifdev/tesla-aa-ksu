#!/system/bin/sh
MODDIR="${0%/*}"
if "$MODDIR/bin/ctl.sh" is-running; then
  echo "Stopping Tesla Android Auto..."
  "$MODDIR/bin/ctl.sh" stop
else
  echo "Starting Tesla Android Auto..."
  "$MODDIR/bin/ctl.sh" start
fi
"$MODDIR/bin/ctl.sh" status
