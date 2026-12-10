#!/usr/bin/env bash
# Start the daemon with temporary config + storage, check /health and the
# console route, then stop it. Works on Linux and macOS without GNU-only flags.
#
#   BINARY=target/debug/lm-swarm scripts/smoke-daemon.sh
#
# Exits 0 only when the process starts, answers /health, and the root route
# follows to a 200. Every temporary file is removed.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

binary="${BINARY:-}"
if [ -z "$binary" ]; then
  if [ -x "$root/target/debug/lm-swarm" ]; then
    binary="$root/target/debug/lm-swarm"
  else
    echo "[smoke] building debug binary"
    cargo build -p lm-swarm-daemon --bin lm-swarm
    binary="$root/target/debug/lm-swarm"
  fi
fi
[ -x "$binary" ] || { echo "[smoke] FAIL: binary not executable: $binary"; exit 1; }

tmp="$(mktemp -d "${TMPDIR:-/tmp}/lm-swarm-smoke.XXXXXX")"
pid=""
cleanup() {
  if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null || true
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.2
    done
    kill -9 "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  rm -rf "$tmp"
}
trap cleanup EXIT INT TERM

# A free loopback port, chosen by the OS.
port="$("$binary" --help >/dev/null 2>&1; python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
)"
[ -n "$port" ] || { echo "[smoke] FAIL: could not pick a port (python3 needed)"; exit 1; }

"$binary" --init-config "$tmp/lm-swarm.toml" >/dev/null

# Rewrite only the gateway bind and the discovery switch; leave every other key.
awk -v port="$port" '
  /^\[discovery\]/ { in_discovery = 1 }
  /^\[/ && !/^\[discovery\]/ { if (in_discovery) in_discovery = 0 }
  { if ($0 ~ /^bind_addr =/) print "bind_addr = \"127.0.0.1:" port "\""; else if (in_discovery && $0 ~ /^enabled = true/) print "enabled = false"; else print }
' "$tmp/lm-swarm.toml" > "$tmp/config.toml"
mv "$tmp/config.toml" "$tmp/lm-swarm.toml"

echo "[smoke] starting $binary on 127.0.0.1:$port"
"$binary" --config "$tmp/lm-swarm.toml" --data-dir "$tmp/data" >"$tmp/log" 2>&1 &
pid=$!

health=""
tries=0
while [ "$tries" -lt 100 ]; do
  tries=$((tries + 1))
  if ! kill -0 "$pid" 2>/dev/null; then
    echo "[smoke] FAIL: daemon exited during startup"
    tail -20 "$tmp/log" || true
    exit 1
  fi
  health="$(curl -s -m 1 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/health" || true)"
  [ "$health" = "200" ] && break
  sleep 0.3
done
if [ "$health" != "200" ]; then
  echo "[smoke] FAIL: /health returned ${health:-no answer}"
  tail -20 "$tmp/log" || true
  exit 1
fi

if [ -f "$root/frontend/dist/index.html" ]; then
  page="$(curl -s -m 5 "http://127.0.0.1:$port/" || true)"
  if ! printf '%s' "$page" | grep -q '<div id="root">'; then
    echo "[smoke] FAIL: / did not return the built console"
    exit 1
  fi
  asset="$(printf '%s' "$page" | sed -n 's/.*src="\([^"]*\)".*/\1/p' | head -1)"
  if [ -n "$asset" ]; then
    asset_code="$(curl -s -m 5 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port$asset" || true)"
    if [ "$asset_code" != "200" ]; then
      echo "[smoke] FAIL: console asset $asset returned HTTP $asset_code"
      exit 1
    fi
  fi
  echo "[smoke] PASS: /health 200, / served the console"
else
  root_code="$(curl -s -L -m 5 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/" || true)"
  if [ "$root_code" != "200" ]; then
    echo "[smoke] FAIL: / followed to HTTP $root_code"
    exit 1
  fi
  echo "[smoke] PASS: /health 200, / -> 200 (no console build present)"
fi
