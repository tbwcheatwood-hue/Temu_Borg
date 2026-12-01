#!/usr/bin/env bash
# Install lm-swarm as a background service on Linux (systemd) or macOS (launchd).
set -euo pipefail

BINARY="${1:-./target/release/lm-swarm}"
ETC_DIR="/etc/lm-swarm"
VAR_DIR="/var/lib/lm-swarm"

echo "[lm-swarm-install] creating directories"
sudo mkdir -p "$ETC_DIR" "$VAR_DIR"

echo "[lm-swarm-install] writing default config"
sudo "$BINARY" --init-config "$ETC_DIR/lm-swarm.toml"

case "$(uname -s)" in
  Linux*)
    echo "[lm-swarm-install] installing systemd service"
    sudo cp services/linux/lm-swarm.service /etc/systemd/system/lm-swarm.service
    sudo systemctl daemon-reload
    sudo systemctl enable --now lm-swarm
    echo "[lm-swarm-install] done. sudo systemctl status lm-swarm"
    ;;
  Darwin*)
    echo "[lm-swarm-install] installing launchd service"
    sudo mkdir -p /Library/LaunchDaemons
    sudo cp services/macos/io.lmswarm.node.plist /Library/LaunchDaemons/io.lmswarm.node.plist
    sudo chown root:wheel /Library/LaunchDaemons/io.lmswarm.node.plist
    sudo launchctl load /Library/LaunchDaemons/io.lmswarm.node.plist
    echo "[lm-swarm-install] done. sudo launchctl list | grep lmswarm"
    ;;
  *)
    echo "unsupported OS: $(uname -s)"
    exit 1
    ;;
esac
