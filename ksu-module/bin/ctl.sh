#!/system/bin/sh
MODDIR="$(cd "$(dirname "$0")/.." && pwd)"
DATA_DIR="/data/adb/tesla_aa_ksu"
CFG="$DATA_DIR/config.env"
PID_FILE="$DATA_DIR/daemon.pid"
SUP_PID_FILE="$DATA_DIR/supervisor.pid"
WATCH_PID_FILE="$DATA_DIR/bt_watch.pid"
WANT_FILE="$DATA_DIR/want_running"
HOTSPOT_BY_US="$DATA_DIR/hotspot_by_us"
LOCK_DIR="$DATA_DIR/ctl.lock"
LOG_FILE="$DATA_DIR/logs/daemon.log"
BT_LOG_FILE="$DATA_DIR/logs/bt_watch.log"
DAEMON="$MODDIR/bin/tesla-aa-daemon"
HOTSPOT_DEX="$MODDIR/bin/HotspotCtl.dex"
WAKELOCK_NAME="tesla_aa_ksu"
AA_SERVICE="com.google.android.projection.gearhead/com.google.android.projection.gearhead.companion.DeveloperHeadUnitNetworkService"

mkdir -p "$DATA_DIR/certs" "$DATA_DIR/logs"
[ -f "$CFG" ] && . "$CFG"

# Return $1 if it is a non-negative integer, otherwise $2 (guards every arithmetic test)
num_or() {
  case "$1" in
    ''|*[!0-9]*) echo "$2" ;;
    *) echo "$1" ;;
  esac
}

# Normalize a boolean-ish config value to true/false with a default
bool_or() {
  case "$1" in
    true|1) echo "true" ;;
    false|0) echo "false" ;;
    *) echo "$2" ;;
  esac
}

load_defaults() {
  DOMAIN="${DOMAIN:-aa.example.com}"
  VIRTUAL_IP="${VIRTUAL_IP:-3.3.3.3}"
  HTTPS_PORT="$(num_or "$HTTPS_PORT" 8443)"
  HTTP_PORT="$(num_or "$HTTP_PORT" 8080)"
  case "$MODE" in apps) ;; *) MODE="aa" ;; esac
  APPS_BITRATE="$(num_or "$APPS_BITRATE" 2500)"
  RESOLUTION="${RESOLUTION:-720p}"
  FPS="$(num_or "$FPS" 60)"
  DPI="$(num_or "$DPI" 160)"
  AUDIO_SINKS="$(bool_or "$AUDIO_SINKS" false)"
  LEFT_HAND="$(bool_or "$LEFT_HAND" true)"
  HIDE_CLOCK="$(bool_or "$HIDE_CLOCK" false)"
  NIGHT_MODE="$(bool_or "$NIGHT_MODE" false)"
  case "$SCREEN_MODE" in 16_9) ;; *) SCREEN_MODE="full" ;; esac
  AUTO_BT_WATCH="${AUTO_BT_WATCH:-1}"
  TESLA_BT_MATCH="${TESLA_BT_MATCH:-Tesla}"
  AUTO_HOTSPOT="${AUTO_HOTSPOT:-1}"
  DISCONNECT_DELAY="$(num_or "$DISCONNECT_DELAY" 60)"
}
load_defaults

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

# Atomic lock using mkdir so bt_watch / WebUI / action.sh never race on start/stop.
# The holder PID is recorded so a lock left by a killed process is broken immediately;
# a live holder is waited for up to 20s (do_start can legitimately take ~6-8s).
acquire_lock() {
  i=0
  while ! mkdir "$LOCK_DIR" 2>/dev/null; do
    HOLDER="$(cat "$LOCK_DIR/pid" 2>/dev/null)"
    if [ -n "$HOLDER" ] && ! kill -0 "$HOLDER" 2>/dev/null; then
      rm -rf "$LOCK_DIR" 2>/dev/null
    elif [ "$i" -ge 100 ]; then
      echo "WARN: breaking stale ctl.lock (holder=${HOLDER:-unknown})" >&2
      rm -rf "$LOCK_DIR" 2>/dev/null
      mkdir "$LOCK_DIR" 2>/dev/null
      break
    fi
    sleep 0.2
    i=$((i + 1))
  done
  echo "$$" > "$LOCK_DIR/pid" 2>/dev/null
}

release_lock() {
  # Only release a lock we own (never delete a lock re-acquired by someone else)
  [ "$(cat "$LOCK_DIR/pid" 2>/dev/null)" = "$$" ] && rm -rf "$LOCK_DIR" 2>/dev/null
  true
}

# Trim a log in place (keeps the inode, so processes with an O_APPEND fd keep logging)
trim_log() {
  F="$1"; MAX="$2"; KEEP="$3"
  [ -f "$F" ] || return 0
  SZ="$(wc -c < "$F" 2>/dev/null)"
  SZ="$(num_or "$SZ" 0)"
  if [ "$SZ" -gt "$MAX" ]; then
    tail -n "$KEEP" "$F" > "$F.tmp" 2>/dev/null && cat "$F.tmp" > "$F"
    rm -f "$F.tmp"
  fi
}

# Collect space-padded ancestor PIDs of $$ up to PID 1 so we never kill caller shells
ancestor_pids() {
  CUR="$$"
  OUT=" $CUR "
  DEPTH=0
  while [ -n "$CUR" ] && [ "$CUR" -gt 1 ] 2>/dev/null && [ "$DEPTH" -lt 32 ]; do
    NEXT="$(awk '{ sub(/^.*\) /, ""); print $2; exit }' "/proc/$CUR/stat" 2>/dev/null)"
    case "$NEXT" in
      ''|*[!0-9]*) break ;;
    esac
    case "$OUT" in
      *" $NEXT "*) break ;;
    esac
    OUT="${OUT}${NEXT} "
    CUR="$NEXT"
    DEPTH=$((DEPTH + 1))
  done
  echo "$OUT"
}

# Kill every process matching an exact regex on cmdline (excluding self and all ancestors)
kill_by_cmdline() {
  PATTERN="$1"
  SIG="${2:--TERM}"
  SKIP="$(ancestor_pids)"
  for P in $(pgrep -f "$PATTERN" 2>/dev/null); do
    case "$SKIP" in
      *" $P "*) continue ;;
    esac
    kill "$SIG" "$P" 2>/dev/null || true
  done
}

pid_matches() {
  _P="$1"
  _PAT="$2"
  case "$_P" in ''|*[!0-9]*) return 1 ;; esac
  kill -0 "$_P" 2>/dev/null || return 1
  [ -r "/proc/$_P/cmdline" ] || return 1
  case "$(tr '\0' ' ' < "/proc/$_P/cmdline" 2>/dev/null)" in
    *"$_PAT"*) return 0 ;;
    *) return 1 ;;
  esac
}

is_running() {
  [ -f "$PID_FILE" ] || return 1
  PID="$(cat "$PID_FILE" 2>/dev/null)"
  pid_matches "$PID" "tesla-aa-daemon"
}

sup_running() {
  [ -f "$SUP_PID_FILE" ] || return 1
  SPID="$(cat "$SUP_PID_FILE" 2>/dev/null)"
  pid_matches "$SPID" "_supervise"
}

watch_running() {
  [ -f "$WATCH_PID_FILE" ] || return 1
  WPID="$(cat "$WATCH_PID_FILE" 2>/dev/null)"
  pid_matches "$WPID" "_bt_watch"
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

# Battery temperature in tenths of °C (e.g. 365 = 36.5°C); empty if unknown
battery_temp_dc() {
  T="$(dumpsys battery 2>/dev/null | awk '/temperature:/{print $2; exit}')"
  case "$T" in ''|*[!0-9]*) echo "" ;; *) echo "$T" ;; esac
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
        if (match($0, /([0-9A-Fa-fXx]{2}:){4}[0-9A-Fa-f]{2}:[0-9A-Fa-f]{2}/)) {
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
  iptables -w 5 -t nat -D PREROUTING -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT" 2>/dev/null
  iptables -w 5 -t nat -D OUTPUT -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT" 2>/dev/null
  iptables -w 5 -D INPUT -p tcp --dport "$HTTPS_PORT" -j ACCEPT 2>/dev/null
  true
}

iptables_ensure() {
  iptables -w 5 -t nat -C PREROUTING -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT" 2>/dev/null \
    || iptables -w 5 -t nat -I PREROUTING 1 -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT"
  iptables -w 5 -t nat -C OUTPUT -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT" 2>/dev/null \
    || iptables -w 5 -t nat -I OUTPUT 1 -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT"
  iptables -w 5 -C INPUT -p tcp --dport "$HTTPS_PORT" -j ACCEPT 2>/dev/null \
    || iptables -w 5 -I INPUT 1 -p tcp --dport "$HTTPS_PORT" -j ACCEPT
}

iptables_on() {
  iptables_off
  iptables_ensure
}

aa_port_open() {
  grep -qi ":149D " /proc/net/tcp /proc/net/tcp6 2>/dev/null
}

start_aa_server() {
  if ! aa_port_open; then
    am start-foreground-service -n "$AA_SERVICE" >/dev/null 2>&1 \
      || am startservice -n "$AA_SERVICE" >/dev/null 2>&1 \
      || true
    # Wait up to 2s in 200ms steps instead of blind long sleep
    i=0
    while [ "$i" -lt 10 ]; do
      aa_port_open && break
      sleep 0.2
      i=$((i + 1))
    done
  fi
}

stop_aa_server() {
  am stopservice -n "$AA_SERVICE" >/dev/null 2>&1 || true
  sleep 1
  # Free lingering Android Auto projection/car background RAM (~600 MB) cleanly on car exit
  am force-stop com.google.android.projection.gearhead >/dev/null 2>&1 || true
}

reset_aa_server() {
  am force-stop com.google.android.projection.gearhead >/dev/null 2>&1 || true
  sleep 1
  am start-foreground-service -n "$AA_SERVICE" >/dev/null 2>&1 \
    || am startservice -n "$AA_SERVICE" >/dev/null 2>&1 \
    || true
  sleep 1
}

# Runs the daemon in the foreground of the supervisor; returns the daemon's exit code
launch_daemon_once() {
  [ -f "$CFG" ] && . "$CFG"
  load_defaults

  CERT_ARGS=""
  if [ -f "$DATA_DIR/certs/fullchain.pem" ] && [ -f "$DATA_DIR/certs/privkey.pem" ]; then
    CERT_ARGS="--cert $DATA_DIR/certs/fullchain.pem --key $DATA_DIR/certs/privkey.pem"
  fi

  AUDIO_ARG=""
  [ "$AUDIO_SINKS" = "true" ] && AUDIO_ARG="--audio-sinks"

  echo "=== Starting tesla-aa-daemon (mode=$MODE) $(date) ===" >> "$LOG_FILE"
  # shellcheck disable=SC2086
  RUST_LOG="warn,tesla_aa_daemon=info,android_auto::mediastatus=off" "$DAEMON" \
    --aa-addr 127.0.0.1:5277 \
    --https-listen "0.0.0.0:$HTTPS_PORT" \
    --http-listen "127.0.0.1:$HTTP_PORT" \
    --domain "$DOMAIN" \
    --mode "$MODE" \
    --apps-bitrate "$APPS_BITRATE" \
    --display-server-dex "$MODDIR/bin/VirtualDisplayServer.dex" \
    --resolution "$RESOLUTION" \
    --fps "$FPS" \
    --dpi "$DPI" \
    --left-hand "$LEFT_HAND" \
    --hide-clock "$HIDE_CLOCK" \
    --screen-mode "$SCREEN_MODE" \
    --night-mode "$NIGHT_MODE" \
    $CERT_ARGS \
    $AUDIO_ARG \
    </dev/null >> "$LOG_FILE" 2>&1 &
  DPID=$!
  echo "$DPID" > "$PID_FILE"
  detach_pid "$DPID"
  wait "$DPID"
  RC=$?
  echo "=== tesla-aa-daemon exited ($RC) at $(date) ===" >> "$LOG_FILE"
  if [ "$RC" -eq 42 ] && [ "$MODE" = "aa" ]; then
    echo "=== Auto-resetting Android Auto Head Unit Server after handshake timeout ===" >> "$LOG_FILE"
    reset_aa_server
  fi
  return "$RC"
}

run_supervisor() {
  # Single-instance guard: never run two supervisors side by side
  if sup_running && [ "$SPID" != "$$" ]; then
    exit 0
  fi
  detach_pid $$
  echo $$ > "$SUP_PID_FILE"
  wakelock_on
  FAST_FAILS=0
  while [ -f "$WANT_FILE" ]; do
    [ -f "$CFG" ] && . "$CFG"
    load_defaults
    trim_log "$LOG_FILE" 262144 150
    if [ "$MODE" = "apps" ]; then
      if aa_port_open || pgrep -f com.google.android.projection.gearhead >/dev/null 2>&1; then
        echo "=== Direct Apps Mode active -> stopping gearhead to reclaim RAM/CPU ===" >> "$LOG_FILE"
        stop_aa_server
      fi
    else
      start_aa_server
    fi
    iptables_ensure
    T0="$(date +%s)"
    launch_daemon_once
    RC=$?
    [ -f "$WANT_FILE" ] || break
    RAN=$(( $(date +%s) - T0 ))
    if [ "$RC" -eq 0 ] || [ "$RC" -eq 42 ]; then
      # Intentional restart (config apply / viewport adapt / AA reset): proven 1.5s settle delay
      FAST_FAILS=0
      sleep 1.5
    elif [ "$RAN" -lt 5 ]; then
      # Crash loop protection: back off 1.5s, 3s, 4.5s ... capped at 12s
      FAST_FAILS=$((FAST_FAILS + 1))
      DELAY=$((FAST_FAILS * 15))
      [ "$DELAY" -gt 120 ] && DELAY=120
      echo "=== Fast failure #$FAST_FAILS (rc=$RC after ${RAN}s) -> backing off $((DELAY / 10)).$((DELAY % 10))s ===" >> "$LOG_FILE"
      sleep "$((DELAY / 10)).$((DELAY % 10))"
    else
      FAST_FAILS=0
      sleep 1.5
    fi
  done
  rm -f "$SUP_PID_FILE" "$PID_FILE"
  wakelock_off
}

do_start() {
  acquire_lock
  [ -f "$CFG" ] && . "$CFG"
  load_defaults
  touch "$WANT_FILE"
  if [ "$MODE" = "apps" ]; then
    if aa_port_open || pgrep -f com.google.android.projection.gearhead >/dev/null 2>&1; then
      stop_aa_server
    fi
  else
    start_aa_server
  fi
  iptables_on

  if is_running && sup_running; then
    echo "Already running (pid $(cat "$PID_FILE"))"
    release_lock
    return 0
  fi

  # Clean any orphan daemon or duplicate supervisor before spawning a single clean pair
  pkill -TERM -x tesla-aa-daemon 2>/dev/null || true
  kill_by_cmdline "/ctl\.sh _supervise$" -TERM
  sleep 0.5
  pkill -KILL -x tesla-aa-daemon 2>/dev/null || true
  kill_by_cmdline "/ctl\.sh _supervise$" -KILL
  rm -f "$PID_FILE" "$SUP_PID_FILE"

  # Keep the previous run's log for post-mortem instead of discarding it
  [ -s "$LOG_FILE" ] && mv -f "$LOG_FILE" "$LOG_FILE.prev"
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
    release_lock
  else
    echo "Failed to start tesla-aa-daemon! Check $LOG_FILE"
    tail -n 12 "$LOG_FILE"
    release_lock
    return 1
  fi
}

do_stop() {
  acquire_lock
  rm -f "$WANT_FILE"
  kill_by_cmdline "/ctl\.sh _supervise$" -TERM
  pkill -TERM -x tesla-aa-daemon 2>/dev/null || true
  kill_by_cmdline "VirtualDisplayServer" -TERM
  # Wait up to 1.5s for a clean exit before escalating
  i=0
  while [ "$i" -lt 6 ]; do
    pgrep -x tesla-aa-daemon >/dev/null 2>&1 || break
    sleep 0.25
    i=$((i + 1))
  done
  kill_by_cmdline "/ctl\.sh _supervise$" -KILL
  pkill -KILL -x tesla-aa-daemon 2>/dev/null || true
  kill_by_cmdline "VirtualDisplayServer" -KILL
  rm -f "$PID_FILE" "$SUP_PID_FILE"
  wakelock_off
  iptables_off
  release_lock
  echo "Stopped tesla-aa-daemon, released wakelock, and cleared iptables rules"
  return 0
}

bt_log() {
  echo "[$(date '+%H:%M:%S')] $*" >> "$BT_LOG_FILE"
  trim_log "$BT_LOG_FILE" 65536 80
}

run_bt_watch() {
  # Single-instance guard: a second watcher would duplicate every action and log line
  if watch_running && [ "$WPID" != "$$" ]; then
    exit 0
  fi
  detach_pid $$
  echo $$ > "$WATCH_PID_FILE"
  bt_log "Tesla BT watcher started (pid=$$, match=$TESLA_BT_MATCH, auto_hotspot=$AUTO_HOTSPOT, delay=${DISCONNECT_DELAY}s)"

  # Detect initial state without hijacking an already-manual hotspot
  WAS_CONNECTED=0
  if [ "$AUTO_BT_WATCH" = "1" ] && is_tesla_bt_connected; then
    if is_hotspot_on; then
      # Hotspot already up: keep whatever ownership marker exists (manual stays manual),
      # but make sure the bridge is actually running since we are in the car.
      WAS_CONNECTED=1
      if [ -f "$HOTSPOT_BY_US" ]; then
        bt_log "Initial state: Tesla BT connected & Hotspot ON (module-owned) -> keeping ownership"
      else
        bt_log "Initial state: Tesla BT connected & Hotspot already ON (manual) -> preserving manual ownership"
      fi
      if ! is_running; then
        bt_log "Bridge not running while in car -> starting Android Auto Head Unit Server & daemon..."
        do_start >> "$BT_LOG_FILE" 2>&1
      fi
    else
      bt_log "Initial state: Tesla BT connected, Hotspot OFF"
    fi
  fi

  DISCONN_SINCE=0
  LAST_HS_RETRY=0

  while true; do
    [ -f "$CFG" ] && . "$CFG"
    AUTO_BT_WATCH="${AUTO_BT_WATCH:-1}"
    AUTO_HOTSPOT="${AUTO_HOTSPOT:-1}"
    DISCONNECT_DELAY="$(num_or "$DISCONNECT_DELAY" 60)"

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
              LAST_HS_RETRY="$(date +%s)"
              bt_log "Hotspot turned ON successfully"
            else
              bt_log "WARN: Failed to turn Hotspot ON via HotspotCtl"
            fi
          fi

          # Start AA Head Unit Server + Daemon + iptables
          bt_log "Starting Android Auto Head Unit Server & daemon..."
          do_start >> "$BT_LOG_FILE" 2>&1
        elif [ "$AUTO_HOTSPOT" = "1" ] && [ -f "$HOTSPOT_BY_US" ] && ! is_hotspot_on; then
          # Hotspot dropped while still in car: recover once every 30s if battery < 42.5C
          NOW="$(date +%s)"
          if [ "$((NOW - LAST_HS_RETRY))" -ge 30 ]; then
            LAST_HS_RETRY="$NOW"
            BTEMP="$(battery_temp_dc)"
            if [ -z "$BTEMP" ] || [ "$BTEMP" -lt 425 ]; then
              bt_log "Hotspot dropped (bat=${BTEMP:-?}dC) -> re-enabling Hotspot"
              hotspot_on || bt_log "WARN: hotspot recovery failed"
            else
              bt_log "Hotspot paused by thermal protection (bat=${BTEMP}dC >= 42.5C) — waiting to cool"
            fi
          fi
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
                  hotspot_off || bt_log "WARN: hotspot_off failed"
                fi
              else
                bt_log "Leaving Hotspot untouched (was NOT started by module)"
              fi
            fi
          fi
        fi
      fi
    fi
    # Keep the daemon log bounded even during very long drives
    trim_log "$LOG_FILE" 524288 300
    sleep 4
  done
}

start_watch() {
  acquire_lock
  if watch_running; then
    echo "BT watcher already running (pid $WPID)"
    release_lock
    return 0
  fi
  kill_by_cmdline "/ctl\.sh _bt_watch$" -KILL
  setsid /system/bin/sh "$MODDIR/bin/ctl.sh" _bt_watch </dev/null >/dev/null 2>&1 &
  i=0
  while [ "$i" -lt 10 ]; do
    watch_running && break
    sleep 0.2
    i=$((i + 1))
  done
  if watch_running; then
    echo "Started Tesla BT watcher (pid $WPID)"
    release_lock
  else
    echo "Failed to start Tesla BT watcher"
    release_lock
    return 1
  fi
}

stop_watch() {
  kill_by_cmdline "/ctl\.sh _bt_watch$" -TERM
  sleep 0.3
  kill_by_cmdline "/ctl\.sh _bt_watch$" -KILL
  rm -f "$WATCH_PID_FILE"
  echo "Stopped Tesla BT watcher"
}

# Query the running daemon's local HTTP API (JSON body on stdout)
api_get() {
  URL_PATH="$1"
  if command -v curl >/dev/null 2>&1; then
    curl -fsS -m 2 "http://127.0.0.1:$HTTP_PORT$URL_PATH" 2>/dev/null && return 0
  fi
  if command -v nc >/dev/null 2>&1; then
    printf 'GET %s HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n' "$URL_PATH" \
      | nc -w 2 127.0.0.1 "$HTTP_PORT" 2>/dev/null \
      | tr -d '\r' | sed '1,/^$/d'
    return 0
  fi
  return 1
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
  WANT="false"
  [ -f "$WANT_FILE" ] && WANT="true"
  BT_CONN="false"
  is_tesla_bt_connected && BT_CONN="true"
  HS_ON="false"
  is_hotspot_on && HS_ON="true"
  HS_OWNER="manual"
  [ -f "$HOTSPOT_BY_US" ] && HS_OWNER="auto"
  AA_5277="false"
  aa_port_open && AA_5277="true"
  CERT_OK="false"
  [ -f "$DATA_DIR/certs/fullchain.pem" ] && [ -f "$DATA_DIR/certs/privkey.pem" ] && CERT_OK="true"
  IPT_OK="false"
  iptables -w 5 -t nat -C PREROUTING -d "$VIRTUAL_IP" -p tcp --dport 443 -j REDIRECT --to-ports "$HTTPS_PORT" 2>/dev/null && IPT_OK="true"

  # Thermal info: battery temp (°C, 1 decimal), level, and Android thermal status (0=none .. 6=shutdown)
  BT_DC="$(battery_temp_dc)"
  BAT_TEMP=""
  [ -n "$BT_DC" ] && BAT_TEMP="$((BT_DC / 10)).$((BT_DC % 10))"
  BAT_LEVEL="$(dumpsys battery 2>/dev/null | awk '/^[[:space:]]+level:/{print $2; exit}')"
  BAT_LEVEL="$(num_or "$BAT_LEVEL" "")"
  THERMAL="$(dumpsys thermalservice 2>/dev/null | awk -F': *' '/Thermal Status:/{print $2; exit}')"
  THERMAL="$(num_or "$THERMAL" "")"

  echo "running=$RUNNING pid=$PID supervisor=$SUP want=$WANT bt_watch=$WATCH tesla_bt=$BT_CONN hotspot=$HS_ON hs_owner=$HS_OWNER aa_5277=$AA_5277 cert_ok=$CERT_OK iptables=$IPT_OK domain=$DOMAIN vip=$VIRTUAL_IP mode=$MODE apps_bitrate=$APPS_BITRATE res=$RESOLUTION fps=$FPS dpi=$DPI audio_sinks=$AUDIO_SINKS left_hand=$LEFT_HAND hide_clock=$HIDE_CLOCK screen_mode=$SCREEN_MODE night_mode=$NIGHT_MODE bat_temp=$BAT_TEMP bat_level=$BAT_LEVEL thermal_status=$THERMAL"
}

case "$1" in
  start) do_start ;;
  stop) do_stop; stop_aa_server ;;
  restart) do_stop; do_start ;;
  status) do_status ;;
  is-running) is_running ;;
  api-status) api_get /api/status ;;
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
  logs) tail -n "$(num_or "$2" 40)" "$LOG_FILE" 2>/dev/null ;;
  bt-logs) tail -n "$(num_or "$2" 30)" "$BT_LOG_FILE" 2>/dev/null ;;
  _supervise) run_supervisor ;;
  _bt_watch) run_bt_watch ;;
  *) echo "Usage: $0 {start|stop|restart|status|api-status|aa-start|aa-stop|aa-reset|hotspot-on|hotspot-off|hotspot-status|bt-status|watch-start|watch-stop|iptables-on|iptables-off|logs [n]|bt-logs [n]}" ;;
esac
