#!/usr/bin/env bash
# Build a versioned, checksummed release archive for the host platform.
# Nothing is uploaded or published. The default output is dist/, override with
# DIST_DIR=/some/path.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

version="$(awk -F'"' '/^version/ {print $2; exit}' Cargo.toml)"
uname_s="$(uname -s)"
case "$uname_s" in
  Linux) os="linux" ;;
  Darwin) os="macos" ;;
  *) echo "unsupported OS: $uname_s" >&2; exit 2 ;;
esac
case "$(uname -m)" in
  x86_64|amd64) arch="x86_64" ;;
  arm64|aarch64) arch="aarch64" ;;
  *) echo "unsupported architecture: $(uname -m)" >&2; exit 2 ;;
esac

name="lm-swarm-${version}-${os}-${arch}"
stage="$root/target/package/${name}"
out="${DIST_DIR:-$root/dist}"
rm -rf "$stage"
mkdir -p "$stage/bin" "$stage/share/lm-swarm" "$out"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"
cargo build --release --locked
install -m 0755 "$CARGO_TARGET_DIR/release/lm-swarm" "$stage/bin/lm-swarm"

# A config template with fresh random keys, never the developer's own config.
"$stage/bin/lm-swarm" --init-config "$stage/share/lm-swarm/lm-swarm.toml"
chmod 0600 "$stage/share/lm-swarm/lm-swarm.toml"

cp -a README.md LICENSE "$stage/share/lm-swarm/"
if [ -f docs/PLATFORMS.md ]; then
  cp -a docs/PLATFORMS.md "$stage/share/lm-swarm/"
fi
if [ -d services/linux ]; then
  mkdir -p "$stage/share/lm-swarm/systemd"
  cp -a services/linux/*.service "$stage/share/lm-swarm/systemd/"
fi
if [ -d frontend/dist ]; then
  cp -a frontend/dist "$stage/share/lm-swarm/frontend"
fi

cat > "$stage/install.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
dest="${HOME}/.local/bin"
mkdir -p "$dest"
install -m 0755 "$here/bin/lm-swarm" "$dest/lm-swarm"
share="${XDG_DATA_HOME:-$HOME/.local/share}/lm-swarm"
mkdir -p "$share"
if [ -d "$here/share/lm-swarm/frontend" ]; then
  rm -rf "$share/frontend"
  cp -a "$here/share/lm-swarm/frontend" "$share/frontend"
fi
echo "installed $dest/lm-swarm"
echo "console assets: $share/frontend"
echo "config template: $here/share/lm-swarm/lm-swarm.toml"
echo "platform notes:  $here/share/lm-swarm/PLATFORMS.md"
EOF
chmod 0755 "$stage/install.sh"

tar -C "$root/target/package" -czf "$out/${name}.tar.gz" "$name"
if command -v sha256sum >/dev/null 2>&1; then
  (cd "$out" && sha256sum "${name}.tar.gz" > "${name}.tar.gz.sha256")
else
  (cd "$out" && shasum -a 256 "${name}.tar.gz" > "${name}.tar.gz.sha256")
fi

echo "$out/${name}.tar.gz"
cat "$out/${name}.tar.gz.sha256"
