#!/usr/bin/env bash
# Desktop launcher: make sure the daemon and UI are up, then open the browser.
set -u

REPO="/home/livingroom/JAWBS/Temu_Borg"
URL="http://127.0.0.1:5173/"
LOG_DIR="${XDG_STATE_HOME:-$HOME/.local/state}"
LOG="$LOG_DIR/temu-borg-ui.log"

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
