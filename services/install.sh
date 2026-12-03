#!/usr/bin/env bash
# Install lm-swarm as a background service.
#
# Linux, default: systemd system unit running as the dedicated `lm-swarm` user
#                  (binary in /opt/lm-swarm, config in /etc/lm-swarm). Needs sudo.
# Linux, --user:   systemd user unit running as the current user, so the daemon
#                  can reach that user's `lms` CLI. Binary copied to
#                  ~/.local/bin, config stays where it is (--config).
# macOS:           launchd daemon as the unprivileged lm-swarm user (needs sudo).
#
# Usage: install.sh [--user] [--config FILE] [BINARY]
#   BINARY defaults to ./target/release/lm-swarm.
#   --config FILE   config to run with (created by --init-config if missing).
#                   Default: <repo>/lm-swarm.toml for --user, /etc/lm-swarm/lm-swarm.toml otherwise.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
UNIT_SOURCE="$ROOT/services/linux/lm-swarm.service"
USER_UNIT_SOURCE="$ROOT/services/linux/lm-swarm.user.service"

# Write the user unit with the binary and config filled in. The values are
# inserted as text, so a path containing $(...) or backticks is not executed.
render_unit() {
  local src="$1" dst="$2" binary="$3" config="$4" line
  : > "$dst"
  while IFS= read -r line || [ -n "$line" ]; do
    line="${line//@BIN@/$binary}"
    line="${line//@CONFIG@/$config}"
    printf '%s\n' "$line" >> "$dst"
  done < "$src"
}

MODE="system"
BINARY=""
CONFIG=""
OS_ARGS=()

while [ $# -gt 0 ]; do
  case "$1" in
    --user) MODE="user" ;;
    --config)
      [ $# -ge 2 ] || { echo "--config needs a file argument" >&2; exit 2; }
      CONFIG="$2"
      shift
      ;;
    -h|--help)
      sed -n '2,13p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    -*) echo "unknown option: $1" >&2; exit 2 ;;
    *) BINARY="$1" ;;
  esac
  shift
done

BINARY="${BINARY:-$ROOT/target/release/lm-swarm}"
[ -x "$BINARY" ] || { echo "binary not found or not executable: $BINARY" >&2; exit 1; }
BINARY="$(cd "$(dirname "$BINARY")" && pwd)/$(basename "$BINARY")"

if [ "$MODE" = "user" ] && [ "$(uname -s)" != "Linux" ]; then
  echo "--user is only supported on Linux (systemd user unit)" >&2
  exit 2
fi

# --init-config overwrites unconditionally, so only run it when the file is missing.
init_config_if_missing() {
  local bin="$1" cfg="$2"
  if [ -e "$cfg" ]; then
    echo "[lm-swarm-install] keeping existing config $cfg"
  else
    mkdir -p "$(dirname "$cfg")"
    "$bin" --init-config "$cfg"
    chmod 600 "$cfg"
    echo "[lm-swarm-install] wrote default config $cfg"
  fi
}

case "$(uname -s)" in
  Linux*)
    if [ "$MODE" = "user" ]; then
      CONFIG="${CONFIG:-$ROOT/lm-swarm.toml}"
      BIN_DIR="${HOME}/.local/bin"
      UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
      mkdir -p "$BIN_DIR" "$UNIT_DIR"
      install -m 755 "$BINARY" "$BIN_DIR/lm-swarm"
      init_config_if_missing "$BIN_DIR/lm-swarm" "$CONFIG"
      CONFIG="$(cd "$(dirname "$CONFIG")" && pwd)/$(basename "$CONFIG")"
      render_unit "$USER_UNIT_SOURCE" "$UNIT_DIR/lm-swarm.service" "$BIN_DIR/lm-swarm" "$CONFIG"
      systemctl --user daemon-reload
      # Restart rather than `enable --now`: an already-running unit would keep the old binary.
      systemctl --user enable lm-swarm.service
      systemctl --user restart lm-swarm.service
      echo "[lm-swarm-install] done. systemctl --user status lm-swarm"
    else
      CONFIG="${CONFIG:-/etc/lm-swarm/lm-swarm.toml}"
      ETC_DIR="$(dirname "$CONFIG")"
      VAR_DIR="/var/lib/lm-swarm"
      OPT_DIR="/opt/lm-swarm"

      echo "[lm-swarm-install] creating user and directories"
      if ! id lm-swarm >/dev/null 2>&1; then
        sudo useradd --system --home-dir "$VAR_DIR" --shell /usr/sbin/nologin lm-swarm
      fi
      sudo mkdir -p "$ETC_DIR" "$VAR_DIR" "$OPT_DIR"
      sudo chown lm-swarm:lm-swarm "$VAR_DIR"

      echo "[lm-swarm-install] installing binary"
      sudo install -o root -g root -m 755 "$BINARY" "$OPT_DIR/lm-swarm"

      echo "[lm-swarm-install] writing default config"
      init_config_if_missing "$BINARY" "$CONFIG"
      sudo chown root:lm-swarm "$CONFIG"
      sudo chmod 640 "$CONFIG"

      echo "[lm-swarm-install] installing systemd service"
      sudo cp "$UNIT_SOURCE" /etc/systemd/system/lm-swarm.service
      sudo systemctl daemon-reload
      sudo systemctl enable lm-swarm.service
      sudo systemctl restart lm-swarm.service
      # A dedicated system user has no LM Studio session of its own; the daemon
      # only finds `lms` if it is installed system-wide (e.g. /usr/local/bin).
      echo "[lm-swarm-install] done. sudo systemctl status lm-swarm"
    fi
    ;;
  Darwin*)
    CONFIG="${CONFIG:-/etc/lm-swarm/lm-swarm.toml}"
    echo "[lm-swarm-install] creating user and directories"
    if ! id lm-swarm >/dev/null 2>&1; then
      uid=450
      while id "$uid" >/dev/null 2>&1; do
        uid=$((uid + 1))
      done
      sudo dscl . -create /Users/lm-swarm
      sudo dscl . -create /Users/lm-swarm UserShell /usr/bin/false
      sudo dscl . -create /Users/lm-swarm RealName "LM Swarm"
      sudo dscl . -create /Users/lm-swarm UniqueID "$uid"
      sudo dscl . -create /Users/lm-swarm PrimaryGroupID 20
      sudo dscl . -create /Users/lm-swarm NFSHomeDirectory /var/lib/lm-swarm
    fi
    sudo mkdir -p /etc/lm-swarm /var/lib/lm-swarm /opt/lm-swarm /Library/LaunchDaemons
    sudo chown lm-swarm:staff /var/lib/lm-swarm
    sudo install -o root -g wheel -m 755 "$BINARY" /opt/lm-swarm/lm-swarm
    echo "[lm-swarm-install] writing default config"
    init_config_if_missing "$BINARY" "$CONFIG"
    sudo chown lm-swarm:staff "$CONFIG"
    sudo chmod 600 "$CONFIG"
    sudo touch /var/log/lm-swarm.log /var/log/lm-swarm.err.log
    sudo chown lm-swarm:staff /var/log/lm-swarm.log /var/log/lm-swarm.err.log
    echo "[lm-swarm-install] installing launchd service"
    sudo cp "$ROOT/services/macos/io.lmswarm.node.plist" /Library/LaunchDaemons/io.lmswarm.node.plist
    sudo chown root:wheel /Library/LaunchDaemons/io.lmswarm.node.plist
    sudo launchctl load /Library/LaunchDaemons/io.lmswarm.node.plist
    echo "[lm-swarm-install] done. sudo launchctl list | grep lmswarm"
    ;;
  *)
    echo "unsupported OS: $(uname -s)"
    exit 1
    ;;
esac
