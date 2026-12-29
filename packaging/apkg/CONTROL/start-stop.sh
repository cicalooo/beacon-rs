#!/bin/sh
# ADM start/stop hook for Beacon. Runs unprivileged as BEACON_USER (default: beacon)
# when running as root, owning only state files (never media folders).
set -u

NAME=Beacon
PKG_PATH=/usr/local/AppCentral/Beacon
BIN="$PKG_PATH/beacon"
CFG="$PKG_PATH/beacon.toml"
LOG="$PKG_PATH/beacon.log"
PIDFILE="$PKG_PATH/beacon.pid"
RUN_USER="${BEACON_USER:-beacon}"

running_pids() {
    for p in /proc/[0-9]*; do
        [ -r "$p/comm" ] || continue
        if grep -qx beacon "$p/comm" 2>/dev/null; then
            echo "${p##*/}"
        fi
    done
}

ensure_run_user() {
    [ "$(id -u)" -eq 0 ] || return 1
    if id "$RUN_USER" >/dev/null 2>&1; then
        return 0
    fi
    if command -v adduser >/dev/null 2>&1; then
        adduser -S -D -H "$RUN_USER" >/dev/null 2>&1 || return 1
    elif command -v useradd >/dev/null 2>&1; then
        useradd --system --no-create-home --shell /sbin/nologin "$RUN_USER" >/dev/null 2>&1 || return 1
    else
        return 1
    fi
    id "$RUN_USER" >/dev/null 2>&1
}

start() {
    pids="$(running_pids)"
    if [ -n "$pids" ]; then
        echo "beacon already running (pid $pids)"
        return 0
    fi
    [ -f "$CFG" ] || cp "$PKG_PATH/beacon.example.toml" "$CFG"
    mkdir -p "$PKG_PATH/data"
    chmod +x "$BIN" 2>/dev/null
    export PATH="/usr/local/bin:/usr/builtin/bin:/usr/bin:/bin:$PATH"
    cd "$PKG_PATH" || exit 1

    user_flag=""
    if ensure_run_user; then
        # Only chown Beacon's own state files/dir; never touch media folders.
        chown -R "$RUN_USER" "$PKG_PATH/data" 2>/dev/null || true
        chown "$RUN_USER" "$CFG" 2>/dev/null || true
        : > "$LOG"
        chown "$RUN_USER" "$LOG" 2>/dev/null || true
        user_flag="-user $RUN_USER"
    elif [ "$(id -u)" -eq 0 ]; then
        echo "beacon: warning: could not create/find user '$RUN_USER'; starting without -user drop" >> "$LOG"
    fi

    # shellcheck disable=SC2086
    nohup "$BIN" -config "$CFG" $user_flag >> "$LOG" 2>&1 &
    echo $! > "$PIDFILE"
}

stop() {
    if [ -f "$PIDFILE" ]; then
        kill "$(cat "$PIDFILE")" 2>/dev/null
        rm -f "$PIDFILE"
    fi
    pids="$(running_pids)"
    if [ -n "$pids" ]; then
        # shellcheck disable=SC2086
        kill $pids 2>/dev/null
        i=0
        while [ "$i" -lt 10 ]; do
            pids="$(running_pids)"
            [ -z "$pids" ] && break
            sleep 1
            i=$((i + 1))
        done
        if [ -n "$pids" ]; then
            # shellcheck disable=SC2086
            kill -9 $pids 2>/dev/null
        fi
    fi
}

case "$1" in
    start)   start ;;
    stop)    stop ;;
    restart) stop; sleep 1; start ;;
    *) echo "usage: $0 {start|stop|restart}"; exit 1 ;;
esac
exit 0
