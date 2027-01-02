#!/system/bin/sh
ui_print "- Installing Tesla Android Auto (KSU)"

DATA_DIR="/data/adb/tesla_aa_ksu"
mkdir -p "$DATA_DIR/certs" "$DATA_DIR/logs" "$DATA_DIR/icons"

if [ ! -f "$DATA_DIR/config.env" ]; then
  cat > "$DATA_DIR/config.env" << 'EOF'
# Tesla Android Auto (KSU) Configuration
DOMAIN="aa.example.com"
VIRTUAL_IP="3.3.3.3"
HTTPS_PORT="8443"
HTTP_PORT="8080"
MODE="aa"
APPS_BITRATE="2500"
RESOLUTION="720p"
FPS="60"
DPI="160"
AUDIO_SINKS="false"
LEFT_HAND="true"
HIDE_CLOCK="false"
SCREEN_MODE="full"
NIGHT_MODE="false"
AUTO_START="0"
AUTO_BT_WATCH="1"
TESLA_BT_MATCH="Tesla"
AUTO_HOTSPOT="1"
DISCONNECT_DELAY="60"
EOF
fi

set_perm_recursive "$MODPATH" 0 0 0755 0644
set_perm "$MODPATH/bin/tesla-aa-daemon" 0 0 0755
set_perm "$MODPATH/bin/HotspotCtl.dex" 0 0 0644
set_perm "$MODPATH/bin/IconExtractor.dex" 0 0 0644
set_perm "$MODPATH/bin/VirtualDisplayServer.dex" 0 0 0644
set_perm "$MODPATH/bin/ctl.sh" 0 0 0755
set_perm "$MODPATH/service.sh" 0 0 0755
set_perm "$MODPATH/action.sh" 0 0 0755

ui_print "- Config dir: $DATA_DIR"
ui_print "- Open KernelSU WebUI or run action button to control!"
