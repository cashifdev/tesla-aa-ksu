#!/system/bin/sh
MODDIR="$(cd "$(dirname "$0")/.." && pwd)"
DATA_DIR="/data/adb/tesla_aa_ksu"
CFG="$DATA_DIR/config.env"
PID_FILE="$DATA_DIR/daemon.pid"
SUP_PID_FILE="$DATA_DIR/supervisor.pid"
WATCH_PID_FILE="$DATA_DIR/bt_watch.pid"
WANT_FILE="$DATA_DIR/want_running"
HOTSPOT_BY_US="$DATA_DIR/hotspot_by_us"
LOG_FILE="$DATA_DIR/logs/daemon.log"
BT_LOG_FILE="$DATA_DIR/logs/bt_watch.log"
DAEMON="$MODDIR/bin/tesla-aa-daemon"
HOTSPOT_DEX="$MODDIR/bin/HotspotCtl.dex"
WAKELOCK_NAME="tesla_aa_ksu"

mkdir -p "$DATA_DIR/certs" "$DATA_DIR/logs"
[ -f "$CFG" ] && . "$CFG"

DOMAIN="${DOMAIN:-aa.example.com}"
VIRTUAL_IP="${VIRTUAL_IP:-3.3.3.3}"
HTTPS_PORT="${HTTPS_PORT:-8443}"
HTTP_PORT="${HTTP_PORT:-8080}"
RESOLUTION="${RESOLUTION:-720p}"
FPS="${FPS:-60}"
DPI="${DPI:-160}"
AUDIO_SINKS="${AUDIO_SINKS:-false}"
AUTO_BT_WATCH="${AUTO_BT_WATCH:-1}"
TESLA_BT_MATCH="${TESLA_BT_MATCH:-Tesla}"
AUTO_HOTSPOT="${AUTO_HOTSPOT:-1}"
DISCONNECT_DELAY="${DISCONNECT_DELAY:-60}"

# Escape caller's app cgroup (e.g. KernelSU Manager) so Android/OnePlus never SIGKILLs or freezes us
detach_pid() {
  P="$1"
  [ -n "$P" ] || return 0
  for cg in \
    /sys/fs/cgroup/cgroup.procs \
    /dev/freezer/cgroup.procs \
    /dev/cpuctl/cgroup.procs \
    /dev/cpuset/cgroup.procs \
    /dev/memcg/cgroup.procs \
    /dev/blkio/cgroup.procs; do
    [ -w "$cg" ] && echo "$P" > "$cg" 2>/dev/null || true
  done
  [ -w "/proc/$P/oom_score_adj" ] && echo "-1000" > "/proc/$P/oom_score_adj" 2>/dev/null || true
}

wakelock_on() {
  [ -w /sys/power/wake_lock ] && echo "$WAKELOCK_NAME" > /sys/power/wake_lock 2>/dev/null || true
}

wakelock_off() {
  [ -w /sys/power/wake_unlock ] && echo "$WAKELOCK_NAME" > /sys/power/wake_unlock 2>/dev/null || true
}

is_running() {
  [ -f "$PID_FILE" ] || return 1
  PID="$(cat "$PID_FILE" 2>/dev/null)"
  [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null
}

sup_running() {
  [ -f "$SUP_PID_FILE" ] || return 1
  SPID="$(cat "$SUP_PID_FILE" 2>/dev/null)"
  [ -n "$SPID" ] && kill -0 "$SPID" 2>/dev/null
}

watch_running() {
  [ -f "$WATCH_PID_FILE" ] || return 1
  WPID="$(cat "$WATCH_PID_FILE" 2>/dev/null)"
  [ -n "$WPID" ] && kill -0 "$WPID" 2>/dev/null
}

# Check if native Wi-Fi Hotspot (Tethering) is currently ON
is_hotspot_on() {
  dumpsys tethering 2>/dev/null | grep -qE '(wlan|softap|ap_br)[0-9_]* - TetheredState'
}

hotspot_on() {
  if [ -f "$HOTSPOT_DEX" ]; then
    app_process64 -Djava.class.path="$HOTSPOT_DEX" / HotspotCtl on >/dev/null 2>&1
    return $?
  fi
  return 1
}

hotspot_off() {
  if [ -f "$HOTSPOT_DEX" ]; then
    app_process64 -Djava.class.path="$HOTSPOT_DEX" / HotspotCtl off >/dev/null 2>&1
    return $?
  fi
  return 1
}

# Accurate, battery-friendly Tesla Bluetooth detector (early-exits on STATE_DISCONNECTED or line 1800)
is_tesla_bt_connected() {
  [ -f "$CFG" ] && . "$CFG"
  MATCH="${TESLA_BT_MATCH:-Tesla}"
  dumpsys bluetooth_manager 2>/dev/null | awk -v pat="$MATCH" '
    BEGIN {
      pat_l = tolower(pat)
      in_bonded = 0
      n_tails = 0
      in_target_sm = 0
      connected = 0
    }
    /ConnectionState: STATE_DISCONNECTED/ { exit 1 }
    NR > 1800 { exit 1 }
    /Bonded devices:/ { in_bonded = 1; next }
    in_bonded && /^  [A-Za-z]/ { in_bonded = 0 }
    in_bonded {
      if (index(tolower($0), pat_l) > 0) {
        if (match($0, /([0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}/)) {
          mac = substr($0, RSTART, RLENGTH)
          tail = tolower(substr(mac, 13, 5))
          tails[++n_tails] = tail
        }
      }
      next
    }
    n_tails == 0 { next }
    /mActiveDevice:/ {
      low = tolower($0)
      for (i = 1; i <= n_tails; i++) {
        if (index(low, tails[i]) > 0) { connected = 1; exit 0 }
      }
      next
    }
    /=== A2dpStateMachine for / || /mCurrentDevice:/ {
      low = tolower($0)
      in_target_sm = 0
      for (i = 1; i <= n_tails; i++) {
        if (index(low, tails[i]) > 0) {
          in_target_sm = 1
          if (index(low, "(active)") > 0) { connected = 1; exit 0 }
          break
        }
      }
      next
    }
    in_target_sm && (/state=Connected/ || /curState=Connected/) {
      connected = 1
      exit 0
    }
    END { exit (connected ? 0 : 1) }
  '
}

iptables_off() {
  iptables -t nat -D PREROUTING -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT" 2>/dev/null
  iptables -t nat -D OUTPUT -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT" 2>/dev/null
  iptables -D INPUT -p tcp --dport "$HTTPS_PORT" -j ACCEPT 2>/dev/null
  true
}

iptables_ensure() {
  iptables -t nat -C PREROUTING -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT" 2>/dev/null \
    || iptables -t nat -I PREROUTING 1 -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT"
  iptables -t nat -C OUTPUT -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT" 2>/dev/null \
    || iptables -t nat -I OUTPUT 1 -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT"
  iptables -C INPUT -p tcp --dport "$HTTPS_PORT" -j ACCEPT 2>/dev/null \
    || iptables -I INPUT 1 -p tcp --dport "$HTTPS_PORT" -j ACCEPT
}

iptables_on() {
  iptables_off
  iptables_ensure
}

start_aa_server() {
  if ! grep -qi ":149D " /proc/net/tcp /proc/net/tcp6 2>/dev/null; then
    am start-foreground-service -n com.google.android.projection.gearhead/com.google.android.projection.gearhead.companion.DeveloperHeadUnitNetworkService >/dev/null 2>&1 \
      || am startservice -n com.google.android.projection.gearhead/com.google.android.projection.gearhead.companion.DeveloperHeadUnitNetworkService >/dev/null 2>&1 \
      || true
    # Wait up to 2s in 200ms steps instead of blind long sleep
    i=0
    while [ "$i" -lt 10 ]; do
      grep -qi ":149D " /proc/net/tcp /proc/net/tcp6 2>/dev/null && break
      sleep 0.2
      i=$((i + 1))
    done
  fi
}

stop_aa_server() {
  am stopservice -n com.google.android.projection.gearhead/com.google.android.projection.gearhead.companion.DeveloperHeadUnitNetworkService >/dev/null 2>&1 || true
  sleep 1
  # Free lingering Android Auto projection/car background RAM (~600 MB) cleanly on car exit
  am force-stop com.google.android.projection.gearhead >/dev/null 2>&1 || true
}

reset_aa_server() {
  am force-stop com.google.android.projection.gearhead >/dev/null 2>&1 || true
  sleep 1
  am start-foreground-service -n com.google.android.projection.gearhead/com.google.android.projection.gearhead.companion.DeveloperHeadUnitNetworkService >/dev/null 2>&1 \
    || am startservice -n com.google.android.projection.gearhead/com.google.android.projection.gearhead.companion.DeveloperHeadUnitNetworkService >/dev/null 2>&1 \
    || true
  sleep 1
}

launch_daemon_once() {
  [ -f "$CFG" ] && . "$CFG"
  DOMAIN="${DOMAIN:-aa.example.com}"
  VIRTUAL_IP="${VIRTUAL_IP:-3.3.3.3}"
  HTTPS_PORT="${HTTPS_PORT:-8443}"
  HTTP_PORT="${HTTP_PORT:-8080}"
  RESOLUTION="${RESOLUTION:-720p}"
  FPS="${FPS:-60}"
  DPI="${DPI:-160}"
  AUDIO_SINKS="${AUDIO_SINKS:-false}"
  LEFT_HAND="${LEFT_HAND:-true}"
  HIDE_CLOCK="${HIDE_CLOCK:-false}"
  SCREEN_MODE="${SCREEN_MODE:-full}"
  NIGHT_MODE="${NIGHT_MODE:-false}"

  CERT_ARGS=""
  if [ -f "$DATA_DIR/certs/fullchain.pem" ] && [ -f "$DATA_DIR/certs/privkey.pem" ]; then
    CERT_ARGS="--cert $DATA_DIR/certs/fullchain.pem --key $DATA_DIR/certs/privkey.pem"
  fi

  AUDIO_ARG=""
  if [ "$AUDIO_SINKS" = "true" ] || [ "$AUDIO_SINKS" = "1" ]; then
    AUDIO_ARG="--audio-sinks"
  fi

  LH_VAL="true"
  [ "$LEFT_HAND" = "false" ] || [ "$LEFT_HAND" = "0" ] && LH_VAL="false"
  HC_VAL="false"
  [ "$HIDE_CLOCK" = "true" ] || [ "$HIDE_CLOCK" = "1" ] && HC_VAL="true"
  SM_VAL="full"
  [ "$SCREEN_MODE" = "16_9" ] && SM_VAL="16_9"
  NM_VAL="false"
  [ "$NIGHT_MODE" = "true" ] || [ "$NIGHT_MODE" = "1" ] && NM_VAL="true"

  echo "=== Starting tesla-aa-daemon $(date) ===" >> "$LOG_FILE"
  RUST_LOG="warn,tesla_aa_daemon=info" "$DAEMON" \
    --aa-addr 127.0.0.1:5277 \
    --https-listen "0.0.0.0:$HTTPS_PORT" \
    --http-listen "127.0.0.1:$HTTP_PORT" \
    --domain "$DOMAIN" \
    --resolution "$RESOLUTION" \
    --fps "$FPS" \
    --dpi "$DPI" \
    --left-hand "$LH_VAL" \
    --hide-clock "$HC_VAL" \
    --screen-mode "$SM_VAL" \
    --night-mode "$NM_VAL" \
    $CERT_ARGS \
    $AUDIO_ARG \
    </dev/null >> "$LOG_FILE" 2>&1 &
  DPID=$!
  echo "$DPID" > "$PID_FILE"
  detach_pid "$DPID"
  wait "$DPID"
  RC=$?
  echo "=== tesla-aa-daemon exited ($RC) at $(date) ===" >> "$LOG_FILE"
  if [ "$RC" -eq 42 ]; then
    echo "=== Auto-resetting Android Auto Head Unit Server after handshake timeout ===" >> "$LOG_FILE"
    reset_aa_server
  fi
}

run_supervisor() {
  detach_pid $$
  echo $$ > "$SUP_PID_FILE"
  wakelock_on
  while [ -f "$WANT_FILE" ]; do
    if [ -f "$LOG_FILE" ] && [ "$(wc -c < "$LOG_FILE" 2>/dev/null || echo 0)" -gt 262144 ]; then
      tail -n 100 "$LOG_FILE" > "$LOG_FILE.tmp" && mv "$LOG_FILE.tmp" "$LOG_FILE"
    fi
    start_aa_server
    iptables_ensure
    launch_daemon_once
    [ -f "$WANT_FILE" ] && sleep 0.3
  done
  rm -f "$SUP_PID_FILE" "$PID_FILE"
  wakelock_off
}

do_start() {
  touch "$WANT_FILE"
  start_aa_server
  iptables_on

  if is_running && sup_running; then
    echo "Already running (pid $(cat "$PID_FILE"))"
    return 0
  fi

  if is_running && ! sup_running; then
    kill "$(cat "$PID_FILE")" 2>/dev/null || true
    sleep 1
  fi

  : > "$LOG_FILE"
  setsid /system/bin/sh "$MODDIR/bin/ctl.sh" _supervise </dev/null >/dev/null 2>&1 &
  i=0
  while [ "$i" -lt 15 ]; do
    is_running && break
    sleep 0.2
    i=$((i + 1))
  done
  if is_running; then
    echo "Started tesla-aa-daemon (pid $(cat "$PID_FILE"), cgroup-detached + wakelock) -> https://$DOMAIN ($VIRTUAL_IP -> :$HTTPS_PORT)"
  else
    echo "Failed to start tesla-aa-daemon! Check $LOG_FILE"
    tail -n 20 "$LOG_FILE"
    return 1
  fi
}

do_stop() {
  rm -f "$WANT_FILE"
  if is_running; then
    PID="$(cat "$PID_FILE")"
    kill "$PID" 2>/dev/null || true
  fi
  if sup_running; then
    SPID="$(cat "$SUP_PID_FILE")"
    kill "$SPID" 2>/dev/null || true
  fi
  sleep 1
  if is_running; then
    kill -9 "$(cat "$PID_FILE")" 2>/dev/null || true
  fi
  rm -f "$PID_FILE" "$SUP_PID_FILE"
  wakelock_off
  iptables_off
  echo "Stopped tesla-aa-daemon, released wakelock, and cleared iptables rules"
}

bt_log() {
  echo "[$(date '+%H:%M:%S')] $*" >> "$BT_LOG_FILE"
  if [ -f "$BT_LOG_FILE" ] && [ "$(wc -c < "$BT_LOG_FILE" 2>/dev/null || echo 0)" -gt 65536 ]; then
    tail -n 80 "$BT_LOG_FILE" > "$BT_LOG_FILE.tmp" && mv "$BT_LOG_FILE.tmp" "$BT_LOG_FILE"
  fi
}

run_bt_watch() {
  detach_pid $$
  echo $$ > "$WATCH_PID_FILE"
  bt_log "Tesla BT watcher started (pid=$$, match=${TESLA_BT_MATCH:-Tesla}, auto_hotspot=${AUTO_HOTSPOT:-1}, delay=${DISCONNECT_DELAY:-60}s)"

  # Detect initial state without hijacking an already-manual hotspot
  WAS_CONNECTED=0
  if is_tesla_bt_connected; then
    WAS_CONNECTED=1
    if is_hotspot_on; then
      bt_log "Initial state: Tesla BT connected & Hotspot already ON (manual) -> preserving manual ownership"
    else
      bt_log "Initial state: Tesla BT connected, Hotspot OFF"
      WAS_CONNECTED=0
    fi
  fi

  DISCONN_SINCE=0

  while true; do
    [ -f "$CFG" ] && . "$CFG"
    AUTO_BT_WATCH="${AUTO_BT_WATCH:-1}"
    AUTO_HOTSPOT="${AUTO_HOTSPOT:-1}"
    DISCONNECT_DELAY="${DISCONNECT_DELAY:-60}"

    if [ "$AUTO_BT_WATCH" = "1" ]; then
      if is_tesla_bt_connected; then
        # Cancel any pending disconnect countdown
        if [ "$DISCONN_SINCE" -gt 0 ]; then
          bt_log "Tesla BT reconnected during grace period — shutdown cancelled"
          DISCONN_SINCE=0
        fi

        if [ "$WAS_CONNECTED" = "0" ]; then
          WAS_CONNECTED=1
          bt_log "Tesla BT CONNECTED!"

          # Check Hotspot BEFORE toggling so we never turn off a user-started hotspot later
          if is_hotspot_on; then
            rm -f "$HOTSPOT_BY_US"
            bt_log "Hotspot is ALREADY ON (manual) -> will NOT turn it off on disconnect"
          elif [ "$AUTO_HOTSPOT" = "1" ]; then
            bt_log "Hotspot is OFF -> turning Hotspot ON (owned by module)"
            if hotspot_on; then
              touch "$HOTSPOT_BY_US"
              bt_log "Hotspot turned ON successfully"
            else
              bt_log "WARN: Failed to turn Hotspot ON via HotspotCtl"
            fi
          fi

          # Start AA Head Unit Server + Daemon + iptables
          bt_log "Starting Android Auto Head Unit Server & daemon..."
          do_start >> "$BT_LOG_FILE" 2>&1
        fi
      else
        if [ "$WAS_CONNECTED" = "1" ]; then
          NOW="$(date +%s)"
          if [ "$DISCONN_SINCE" -eq 0 ]; then
            DISCONN_SINCE="$NOW"
            bt_log "Tesla BT disconnected — waiting ${DISCONNECT_DELAY}s before stopping..."
          else
            ELAPSED="$((NOW - DISCONN_SINCE))"
            if [ "$ELAPSED" -ge "$DISCONNECT_DELAY" ]; then
              bt_log "Tesla BT disconnected for ${ELAPSED}s -> shutting down AA & daemon"
              WAS_CONNECTED=0
              DISCONN_SINCE=0

              if [ "${AUTO_START:-0}" != "1" ]; then
                do_stop >> "$BT_LOG_FILE" 2>&1
                stop_aa_server
                bt_log "Stopped Android Auto Head Unit Server"
              fi

              # ONLY turn off Hotspot if WE turned it on!
              if [ -f "$HOTSPOT_BY_US" ]; then
                rm -f "$HOTSPOT_BY_US"
                if is_hotspot_on; then
                  bt_log "Turning OFF Hotspot (was started by module)"
                  hotspot_off >> "$BT_LOG_FILE" 2>&1 || bt_log "WARN: hotspot_off failed"
                fi
              else
                bt_log "Leaving Hotspot untouched (was NOT started by module)"
              fi
            fi
          fi
        fi
      fi
    fi
    sleep 4
  done
}

start_watch() {
  if watch_running; then
    echo "BT watcher already running (pid $(cat "$WATCH_PID_FILE"))"
    return 0
  fi
  setsid /system/bin/sh "$MODDIR/bin/ctl.sh" _bt_watch </dev/null >/dev/null 2>&1 &
  sleep 1
  if watch_running; then
    echo "Started Tesla BT watcher (pid $(cat "$WATCH_PID_FILE"))"
  else
    echo "Failed to start Tesla BT watcher"
    return 1
  fi
}

stop_watch() {
  if watch_running; then
    kill "$(cat "$WATCH_PID_FILE")" 2>/dev/null || true
    rm -f "$WATCH_PID_FILE"
    echo "Stopped Tesla BT watcher"
  fi
}

do_status() {
  RUNNING="false"
  PID=""
  if is_running; then
    RUNNING="true"
    PID="$(cat "$PID_FILE")"
  fi
  SUP="false"
  sup_running && SUP="true"
  WATCH="false"
  watch_running && WATCH="true"
  BT_CONN="false"
  is_tesla_bt_connected && BT_CONN="true"
  HS_ON="false"
  is_hotspot_on && HS_ON="true"
  HS_OWNER="manual"
  [ -f "$HOTSPOT_BY_US" ] && HS_OWNER="auto"
  AA_5277="false"
  grep -qi ":149D " /proc/net/tcp /proc/net/tcp6 2>/dev/null && AA_5277="true"
  CERT_OK="false"
  [ -f "$DATA_DIR/certs/fullchain.pem" ] && [ -f "$DATA_DIR/certs/privkey.pem" ] && CERT_OK="true"
  IPT_OK="false"
  iptables -t nat -C PREROUTING -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT" 2>/dev/null && IPT_OK="true"

  echo "running=$RUNNING pid=$PID supervisor=$SUP bt_watch=$WATCH tesla_bt=$BT_CONN hotspot=$HS_ON hs_owner=$HS_OWNER aa_5277=$AA_5277 cert_ok=$CERT_OK iptables=$IPT_OK domain=$DOMAIN vip=$VIRTUAL_IP res=$RESOLUTION fps=$FPS dpi=$DPI"
}

case "$1" in
  start) do_start ;;
  stop) do_stop; stop_aa_server ;;
  restart) do_stop; do_start ;;
  status) do_status ;;
  is-running) is_running ;;
  aa-start) start_aa_server ;;
  aa-stop) stop_aa_server ;;
  aa-reset) reset_aa_server; echo "Reset Android Auto Head Unit Server" ;;
  hotspot-on) hotspot_on && echo "Hotspot ON" ;;
  hotspot-off) hotspot_off && echo "Hotspot OFF" ;;
  hotspot-status) is_hotspot_on && echo "ON" || echo "OFF" ;;
  bt-status) is_tesla_bt_connected && echo "CONNECTED" || echo "DISCONNECTED" ;;
  watch-start) start_watch ;;
  watch-stop) stop_watch ;;
  iptables-on) iptables_on ;;
  iptables-off) iptables_off ;;
  logs) tail -n "${2:-40}" "$LOG_FILE" 2>/dev/null ;;
  bt-logs) tail -n "${2:-30}" "$BT_LOG_FILE" 2>/dev/null ;;
  _supervise) run_supervisor ;;
  _bt_watch) run_bt_watch ;;
  *) echo "Usage: $0 {start|stop|restart|status|aa-start|aa-stop|aa-reset|hotspot-on|hotspot-off|bt-status|watch-start|watch-stop|logs|bt-logs}" ;;
esac
