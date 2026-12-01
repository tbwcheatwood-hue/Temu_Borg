#!/usr/bin/env bash
# Build a release binary and pack an installable archive.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
version="$(awk -F'"' '/^version/ {print $2; exit}' Cargo.toml)"
name="temu-borg-${version}-linux-x86_64"
stage="target/package/${name}"
rm -rf "$stage"
mkdir -p "$stage/bin" "$stage/share/temu-borg"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"
cargo build --release --locked
install -m 0755 "$CARGO_TARGET_DIR/release/lm-swarm" "$stage/bin/lm-swarm"
if [[ -d frontend/dist ]]; then
  cp -a frontend/dist "$stage/share/temu-borg/frontend"
fi
cp -a services docs README.md LICENSE AGENTS.md "$stage/share/temu-borg/"
cat > "$stage/install.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
dest="${HOME}/.local/bin"
mkdir -p "$dest"
install -m 0755 "$here/bin/lm-swarm" "$dest/lm-swarm"
echo "installed $dest/lm-swarm"
echo "config example: $here/share/temu-borg/docs/CONFIG.md"
echo "tool calling: $here/share/temu-borg/docs/TOOLS.md"
EOF
chmod 0755 "$stage/install.sh"
mkdir -p dist
tar -C "target/package" -czf "dist/${name}.tar.gz" "$name"
echo "dist/${name}.tar.gz"
