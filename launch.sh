#!/usr/bin/env bash
# Desktop launcher: make sure the daemon and UI are up, then open the browser.
set -u

LOOPBACK=0
for _arg in "$@"; do
    case "$_arg" in
        --loopback|--local-only) LOOPBACK=1 ;;
    esac
done

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
URL="http://127.0.0.1:5173/"
LOG_DIR="${XDG_STATE_HOME:-$HOME/.local/state}"
LOG="$LOG_DIR/temu-borg-ui.log"
DAEMON_LOG="$LOG_DIR/temu-borg-daemon.log"
ICON="$REPO/assets/temu-borg.png"
if [ -d "${HOME}/.nvm/versions/node" ]; then
    NODE_BIN="$(find "${HOME}/.nvm/versions/node" -mindepth 2 -maxdepth 2 -type d -name bin | sort | tail -1)"
    [ -n "$NODE_BIN" ] && export PATH="${NODE_BIN}:${PATH}"
fi
export PATH="${HOME}/.local/bin:${PATH}"
export DISPLAY="${DISPLAY:-:1}"
export NPM_CONFIG_UPDATE_NOTIFIER=false

install_shortcut() {
    [ -f "$ICON" ] || return 0
    local apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
    local desktop_dir="${XDG_DESKTOP_DIR:-$HOME/Desktop}"
    local launcher="$apps/temu-borg.desktop"
    local tmp
    mkdir -p "$apps" "$desktop_dir" "$LOG_DIR"
    tmp="$(mktemp)"
    cat >"$tmp" <<EOF
[Desktop Entry]
Version=1.0
Type=Application
Name=Temu Borg
GenericName=AI Swarm Console
Comment=Start the Temu Borg daemon and open the console
Exec=$REPO/launch.sh
Icon=$ICON
Terminal=false
Categories=Network;
StartupNotify=true
EOF
    if [ ! -f "$launcher" ] || ! cmp -s "$tmp" "$launcher"; then
        mv "$tmp" "$launcher"
        chmod 755 "$launcher"
    else
        rm -f "$tmp"
    fi
    if [ ! -f "$desktop_dir/Temu Borg.desktop" ] || ! cmp -s "$launcher" "$desktop_dir/Temu Borg.desktop"; then
        cp "$launcher" "$desktop_dir/Temu Borg.desktop"
        chmod 755 "$desktop_dir/Temu Borg.desktop"
    fi
}

wait_for() {
    local url="$1" tries="$2"
    local _
    for _ in $(seq 1 "$tries"); do
        if curl -sf -o /dev/null --max-time 2 "$url"; then
            return 0
        fi
        sleep 0.25
    done
    return 1
}

gateway_port() {
    local cfg="$1" port=""
    if [ -f "$cfg" ]; then
        port="$(awk '/^\[gateway\]/{g=1;next}/^\[/{g=0}g && /^[[:space:]]*bind_addr[[:space:]]*=/{if(match($0,/:([0-9]+)/,m)){print m[1];exit}}' "$cfg" 2>/dev/null || true)"
    fi
    printf '%s' "${port:-8080}"
}

init_config_if_missing() {
    local bin="$1" cfg="$2"
    [ -f "$cfg" ] && return 0
    "$bin" --init-config "$cfg" >>"$DAEMON_LOG" 2>&1 || return 1
    chmod 600 "$cfg"
    if [ "$LOOPBACK" -eq 0 ]; then
        local tmp
        tmp="$(mktemp)"
        awk '
            /^\[gateway\]/ { g = 1; print; next }
            /^\[/ { g = 0 }
            g && /^[[:space:]]*bind_addr[[:space:]]*=/ { print "bind_addr = \"0.0.0.0:8080\""; next }
            g && /^[[:space:]]*allow_plaintext_lan[[:space:]]*=/ { print "allow_plaintext_lan = true"; next }
            { print }
        ' "$cfg" >"$tmp" && mv "$tmp" "$cfg" && chmod 600 "$cfg"
    fi
}

start_daemon() {
    local cfg="$REPO/lm-swarm.toml"
    local port
    port="$(gateway_port "$cfg")"
    local health_url="http://127.0.0.1:${port}/health"

    if curl -sf -o /dev/null --max-time 2 "$health_url"; then
        return 0
    fi
    systemctl --user start lm-swarm.service >/dev/null 2>&1 || true
    if curl -sf -o /dev/null --max-time 2 "$health_url"; then
        return 0
    fi
    local bin="${HOME}/.local/bin/lm-swarm"
    [ -x "$bin" ] || bin="$REPO/target/release/lm-swarm"
    if [ ! -x "$bin" ]; then
        echo "lm-swarm binary is not installed" >>"$DAEMON_LOG"
        return 1
    fi
    init_config_if_missing "$bin" "$cfg" || return 1
    port="$(gateway_port "$cfg")"
    health_url="http://127.0.0.1:${port}/health"
    nohup "$bin" --config "$cfg" >>"$DAEMON_LOG" 2>&1 &
    wait_for "$health_url" 40
}

fail() {
    if command -v xfce4-terminal >/dev/null 2>&1; then
        xfce4-terminal --title="Temu Borg" --command="bash -lc 'echo Temu Borg did not start.; echo; echo Daemon log:; tail -n 40 \"$DAEMON_LOG\" 2>/dev/null; echo; echo UI log:; tail -n 40 \"$LOG\" 2>/dev/null; echo; exec bash'" &
    fi
    exit 1
}

install_shortcut
mkdir -p "$LOG_DIR"

start_daemon || fail

if ! curl -sf -o /dev/null --max-time 2 "$URL"; then
    cd "$REPO/frontend" || fail
    nohup npm run dev -- --host=:: --port 5173 >>"$LOG" 2>&1 &
    wait_for "$URL" 80 || fail
fi

if command -v xdg-open >/dev/null 2>&1; then
    xdg-open "$URL" >/dev/null 2>&1 &
else
    google-chrome "$URL" >/dev/null 2>&1 &
fi
exit 0
