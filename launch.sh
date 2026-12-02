#!/usr/bin/env bash
# Desktop launcher: make sure the daemon and UI are up, then open the browser.
set -u

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
URL="http://127.0.0.1:5173/"
LOG_DIR="${XDG_STATE_HOME:-$HOME/.local/state}"
LOG="$LOG_DIR/temu-borg-ui.log"
ICON="$REPO/assets/temu-borg.png"

install_shortcut() {
    [ -f "$ICON" ] || return 0
    local apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
    local desktop_dir="${XDG_DESKTOP_DIR:-$HOME/Desktop}"
    local launcher="$apps/temu-borg.desktop"
    mkdir -p "$apps" "$desktop_dir"
    cat >"$launcher" <<EOF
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
    cp "$launcher" "$desktop_dir/Temu Borg.desktop"
    chmod 755 "$launcher" "$desktop_dir/Temu Borg.desktop"
}

install_shortcut

mkdir -p "$LOG_DIR"

systemctl --user start lm-swarm.service >/dev/null 2>&1 || true

if curl -sf -o /dev/null --max-time 2 "$URL"; then
    xdg-open "$URL" >/dev/null 2>&1 &
    exit 0
fi

cd "$REPO/frontend" || exit 1
nohup npm run dev -- --host 127.0.0.1 --port 5173 >>"$LOG" 2>&1 &

for _ in $(seq 1 40); do
    if curl -sf -o /dev/null --max-time 2 "$URL"; then
        xdg-open "$URL" >/dev/null 2>&1 &
        exit 0
    fi
    sleep 0.25
done

if command -v gnome-terminal >/dev/null 2>&1; then
    gnome-terminal -- bash -c "echo 'Temu Borg UI did not start. Log:'; cat '$LOG'; echo; exec bash" &
fi
exit 1
