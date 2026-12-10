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
# Usage: install.sh [OPTIONS] [BINARY]
#   BINARY defaults to ./target/release/lm-swarm.
#   --user                  install as a systemd user unit (Linux only)
#   --build                 run `cargo build --release` before installing
#   --config FILE           config to run with (created by --init-config if missing).
#                           Default: <repo>/lm-swarm.toml for --user, /etc/lm-swarm/lm-swarm.toml otherwise.
#   --inference-url URL     set node.inference_url (e.g. http://127.0.0.1:1234/v1)
#   --share lan|tailscale   share the gateway beyond this host (default: local-only)
#                           LAN/Tailscale sharing is previewed but firewall rules are NOT
#                           changed unless --apply-firewall is also passed.
#   --apply-firewall        apply the previewed firewall changes (needs sudo)
#   --loopback, --local-only
#                           force local-only binding on an existing config
#   --seed PEER             add seed peer host:port / ip:port to discovery.manual_peers (repeatable/comma-separated)
#   --gateway-key KEY       set auth.gateway_api_key in the config
#   --admin-key KEY         set auth.admin_api_key in the config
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

normalize_peer() {
  local raw="$1" lower
  raw="${raw#"${raw%%[![:space:]]*}"}"
  raw="${raw%"${raw##*[![:space:]]}"}"
  lower="$(printf '%s' "$raw" | tr '[:upper:]' '[:lower:]')"
  case "$lower" in
    http://*) raw="${raw:7}" ;;
    https://*) raw="${raw:8}" ;;
  esac
  while [ "${raw%/}" != "$raw" ]; do
    raw="${raw%/}"
  done
  printf '%s' "$raw"
}

MODE="system"
BINARY=""
CONFIG=""
INFERENCE_URL=""
BUILD_RELEASE=0
LOOPBACK=1
BIND_EXPLICIT=0
SHARE=""
APPLY_FIREWALL=0
SEEDS=()
GATEWAY_KEY=""
ADMIN_KEY=""

while [ $# -gt 0 ]; do
  case "$1" in
    --user) MODE="user" ;;
    --build) BUILD_RELEASE=1 ;;
    --config)
      [ $# -ge 2 ] || { echo "--config needs a file argument" >&2; exit 2; }
      CONFIG="$2"
      shift
      ;;
    --inference-url)
      [ $# -ge 2 ] || { echo "--inference-url needs a URL argument" >&2; exit 2; }
      INFERENCE_URL="$2"
      shift
      ;;
    --loopback|--local-only)
      LOOPBACK=1
      BIND_EXPLICIT=1
      ;;
    --share)
      [ $# -ge 2 ] || { echo "--share needs 'lan' or 'tailscale'" >&2; exit 2; }
      case "$(printf '%s' "$2" | tr '[:upper:]' '[:lower:]')" in
        lan|tailscale) SHARE="$2" ;;
        *) echo "--share must be 'lan' or 'tailscale'" >&2; exit 2 ;;
      esac
      LOOPBACK=0
      BIND_EXPLICIT=1
      shift
      ;;
    --apply-firewall)
      APPLY_FIREWALL=1
      ;;
    --seed)
      [ $# -ge 2 ] || { echo "--seed needs a peer argument" >&2; exit 2; }
      IFS=',' read -r -a _seed_parts <<< "$2"
      for _s in "${_seed_parts[@]}"; do
        _norm="$(normalize_peer "$_s")"
        [ -n "$_norm" ] && SEEDS+=("$_norm")
      done
      shift
      ;;
    --gateway-key)
      [ $# -ge 2 ] || { echo "--gateway-key needs a key argument" >&2; exit 2; }
      GATEWAY_KEY="$2"
      shift
      ;;
    --admin-key)
      [ $# -ge 2 ] || { echo "--admin-key needs a key argument" >&2; exit 2; }
      ADMIN_KEY="$2"
      shift
      ;;
    -h|--help)
      sed -n '2,32p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    -*) echo "unknown option: $1" >&2; exit 2 ;;
    *) BINARY="$1" ;;
  esac
  shift
done

if [ "$BUILD_RELEASE" -eq 1 ]; then
  echo "[lm-swarm-install] building release binary (cargo build --release)"
  (cd "$ROOT" && cargo build --release)
fi

BINARY="${BINARY:-$ROOT/target/release/lm-swarm}"
[ -x "$BINARY" ] || { echo "binary not found or not executable: $BINARY (pass --build or build with cargo build --release)" >&2; exit 1; }
BINARY="$(cd "$(dirname "$BINARY")" && pwd)/$(basename "$BINARY")"

if [ "$MODE" = "user" ] && [ "$(uname -s)" != "Linux" ]; then
  echo "--user is only supported on Linux (systemd user unit)" >&2
  exit 2
fi

CREATED_CONFIG=0

# --init-config overwrites unconditionally, so only run it when the file is missing.
init_config_if_missing() {
  local bin="$1" cfg="$2" sudo_cmd="${3:-}" mode_perm="${4:-600}"
  if [ -n "$sudo_cmd" ] && $sudo_cmd test -e "$cfg" 2>/dev/null; then
    echo "[lm-swarm-install] keeping existing config $cfg"
  elif [ -z "$sudo_cmd" ] && [ -e "$cfg" ]; then
    echo "[lm-swarm-install] keeping existing config $cfg"
  else
    $sudo_cmd mkdir -p "$(dirname "$cfg")"
    $sudo_cmd "$bin" --init-config "$cfg"
    $sudo_cmd chmod "$mode_perm" "$cfg"
    CREATED_CONFIG=1
    echo "[lm-swarm-install] wrote default config $cfg"
  fi
}

# Section-aware TOML update for bind_addr, allow_plaintext_lan, manual_peers, and API keys.
configure_toml() {
  local cfg="$1" sudo_cmd="${2:-}" mode_perm="${3:-600}" owner_spec="${4:-}"
  local apply_bind=0 bind_addr="" allow_lan=""
  # A fresh install is local-only unless --share was given. An existing config
  # keeps its working bind unless the caller explicitly asked to change it.
  if [ "$BIND_EXPLICIT" -eq 1 ] || [ "$CREATED_CONFIG" -eq 1 ]; then
    apply_bind=1
    if [ "$LOOPBACK" -eq 1 ]; then
      bind_addr="127.0.0.1:8080"
      allow_lan="false"
    else
      bind_addr="0.0.0.0:8080"
      allow_lan="true"
    fi
  fi

  local seeds_joined=""
  if [ "${#SEEDS[@]}" -gt 0 ]; then
    seeds_joined="$(printf '%s\n' "${SEEDS[@]}" | awk '!seen[$0]++' | paste -sd ',' -)"
  fi

  if [ "$apply_bind" -eq 0 ] && [ -z "$seeds_joined" ] && [ -z "$GATEWAY_KEY" ] && [ -z "$ADMIN_KEY" ] && [ -z "$INFERENCE_URL" ]; then
    return 0
  fi

  local tmp_in tmp_out
  tmp_in="$(mktemp)"
  tmp_out="$(mktemp)"
  if [ -n "$sudo_cmd" ]; then
    $sudo_cmd cat "$cfg" > "$tmp_in"
  else
    cat "$cfg" > "$tmp_in"
  fi

  awk \
    -v apply_bind="$apply_bind" \
    -v bind_addr="$bind_addr" \
    -v allow_lan="$allow_lan" \
    -v seeds_csv="$seeds_joined" \
    -v gw_key="$GATEWAY_KEY" \
    -v adm_key="$ADMIN_KEY" \
    -v inf_url="$INFERENCE_URL" '
    function toml_escape(s,    r) {
      r = s
      gsub(/\\/, "\\\\", r)
      gsub(/"/, "\\\"", r)
      return r
    }
    function trim(s) {
      sub(/^[[:space:]]+/, "", s)
      sub(/[[:space:]]+$/, "", s)
      return s
    }
    function emit_missing_in_section(sec) {
      if (sec == "node" && inf_url != "" && !wrote_inf) {
        print "inference_url = \"" toml_escape(inf_url) "\""
        wrote_inf = 1
      } else if (sec == "gateway" && apply_bind == 1) {
        if (!wrote_bind) print "bind_addr = \"" toml_escape(bind_addr) "\""
        if (!wrote_lan) print "allow_plaintext_lan = " allow_lan
        wrote_bind = 1; wrote_lan = 1
      } else if (sec == "discovery" && seeds_csv != "") {
        if (!wrote_peers) {
          print format_peers_line("")
          wrote_peers = 1
        }
      } else if (sec == "auth") {
        if (gw_key != "" && !wrote_gw) {
          print "gateway_api_key = \"" toml_escape(gw_key) "\""
          wrote_gw = 1
        }
        if (adm_key != "" && !wrote_adm) {
          print "admin_api_key = \"" toml_escape(adm_key) "\""
          wrote_adm = 1
        }
      }
    }
    function extract_quoted_items(raw,    items, n, i, ch, in_q, esc, cur, out) {
      n = length(raw)
      in_q = 0; esc = 0; cur = ""
      for (i = 1; i <= n; i++) {
        ch = substr(raw, i, 1)
        if (!in_q) {
          if (ch == "\"") { in_q = 1; cur = "" }
          else if (ch == "#") break
        } else {
          if (esc) { cur = cur ch; esc = 0 }
          else if (ch == "\\") { esc = 1 }
          else if (ch == "\"") {
            in_q = 0
            peer_count++
            peers[peer_count] = cur
            peer_seen[cur] = 1
          } else {
            cur = cur ch
          }
        }
      }
    }
    function format_peers_line(existing_raw,    n_add, add_arr, i, p, line) {
      peer_count = 0
      delete peers
      delete peer_seen
      if (existing_raw != "") {
        extract_quoted_items(existing_raw)
      }
      n_add = split(seeds_csv, add_arr, ",")
      for (i = 1; i <= n_add; i++) {
        p = trim(add_arr[i])
        if (p != "" && !(p in peer_seen)) {
          peer_count++
          peers[peer_count] = p
          peer_seen[p] = 1
        }
      }
      line = "manual_peers = ["
      for (i = 1; i <= peer_count; i++) {
        if (i > 1) line = line ", "
        line = line "\"" toml_escape(peers[i]) "\""
      }
      line = line "]"
      return line
    }
    BEGIN {
      section = ""
      wrote_bind = 0; wrote_lan = 0; wrote_peers = 0; wrote_gw = 0; wrote_adm = 0; wrote_inf = 0
      in_peers_multiline = 0; peers_buf = ""
    }
    {
      if (in_peers_multiline) {
        peers_buf = peers_buf " " $0
        if ($0 ~ /\]/) {
          in_peers_multiline = 0
          print format_peers_line(peers_buf)
          wrote_peers = 1
          peers_buf = ""
        }
        next
      }

      if ($0 ~ /^[[:space:]]*\[[a-zA-Z0-9_.-]+\][[:space:]]*(#.*)?$/) {
        emit_missing_in_section(section)
        line = trim($0)
        sub(/^\[/, "", line)
        sub(/\].*$/, "", line)
        section = line
        print $0
        next
      }

      if (section == "node" && inf_url != "") {
        if ($0 ~ /^[[:space:]]*inference_url[[:space:]]*=/) {
          print "inference_url = \"" toml_escape(inf_url) "\""
          wrote_inf = 1
          next
        }
      }

      if (section == "gateway" && apply_bind == 1) {
        if ($0 ~ /^[[:space:]]*bind_addr[[:space:]]*=/) {
          print "bind_addr = \"" toml_escape(bind_addr) "\""
          wrote_bind = 1
          next
        }
        if ($0 ~ /^[[:space:]]*allow_plaintext_lan[[:space:]]*=/) {
          print "allow_plaintext_lan = " allow_lan
          wrote_lan = 1
          next
        }
      }

      if (section == "discovery" && seeds_csv != "") {
        if ($0 ~ /^[[:space:]]*manual_peers[[:space:]]*=/) {
          if ($0 ~ /\]/) {
            print format_peers_line($0)
            wrote_peers = 1
          } else {
            in_peers_multiline = 1
            peers_buf = $0
          }
          next
        }
      }

      if (section == "auth") {
        if (gw_key != "" && $0 ~ /^[[:space:]]*gateway_api_key[[:space:]]*=/) {
          print "gateway_api_key = \"" toml_escape(gw_key) "\""
          wrote_gw = 1
          next
        }
        if (adm_key != "" && $0 ~ /^[[:space:]]*admin_api_key[[:space:]]*=/) {
          print "admin_api_key = \"" toml_escape(adm_key) "\""
          wrote_adm = 1
          next
        }
      }

      print $0
    }
    END {
      emit_missing_in_section(section)
      if (inf_url != "" && !wrote_inf) {
        print ""
        print "[node]"
        print "inference_url = \"" toml_escape(inf_url) "\""
      }
      if (apply_bind == 1 && (!wrote_bind || !wrote_lan)) {
        print ""
        print "[gateway]"
        if (!wrote_bind) print "bind_addr = \"" toml_escape(bind_addr) "\""
        if (!wrote_lan) print "allow_plaintext_lan = " allow_lan
      }
      if (seeds_csv != "" && !wrote_peers) {
        print ""
        print "[discovery]"
        print format_peers_line("")
      }
      if ((gw_key != "" && !wrote_gw) || (adm_key != "" && !wrote_adm)) {
        print ""
        print "[auth]"
        if (gw_key != "" && !wrote_gw) print "gateway_api_key = \"" toml_escape(gw_key) "\""
        if (adm_key != "" && !wrote_adm) print "admin_api_key = \"" toml_escape(adm_key) "\""
      }
    }
  ' "$tmp_in" > "$tmp_out"

  if [ -n "$sudo_cmd" ]; then
    $sudo_cmd cp "$tmp_out" "$cfg"
    [ -n "$owner_spec" ] && $sudo_cmd chown "$owner_spec" "$cfg"
    $sudo_cmd chmod "$mode_perm" "$cfg"
  else
    cp "$tmp_out" "$cfg"
    chmod "$mode_perm" "$cfg"
  fi
  rm -f "$tmp_in" "$tmp_out"
}

read_gateway_port() {
  local cfg="$1" sudo_cmd="${2:-}" port=""
  if [ -n "$sudo_cmd" ]; then
    port="$($sudo_cmd awk '/^\[gateway\]/{g=1;next}/^\[/{g=0}g && /^[[:space:]]*bind_addr[[:space:]]*=/{if(match($0,/:([0-9]+)/,m)){print m[1];exit}}' "$cfg" 2>/dev/null || true)"
  else
    port="$(awk '/^\[gateway\]/{g=1;next}/^\[/{g=0}g && /^[[:space:]]*bind_addr[[:space:]]*=/{if(match($0,/:([0-9]+)/,m)){print m[1];exit}}' "$cfg" 2>/dev/null || true)"
  fi
  printf '%s' "${port:-8080}"
}

detect_lan_cidrs() {
  command -v ip >/dev/null 2>&1 || return 0
  ip -4 -o route show scope link 2>/dev/null | awk '
    {
      cidr = $1
      dev = ""
      for (i = 1; i <= NF; i++) {
        if ($i == "dev" && (i + 1) <= NF) { dev = $(i + 1); break }
      }
      if (cidr ~ /^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+\/[0-9]+$/ &&
          cidr !~ /^169\.254\./ &&
          dev != "" &&
          dev != "lo" &&
          dev !~ /^tailscale/ &&
          dev !~ /^docker/ &&
          dev !~ /^br-/ &&
          dev !~ /^veth/ &&
          dev !~ /^virbr/) {
        if (!seen[cidr]++) print cidr
      }
    }
  '
}

read_bind_addr() {
  local cfg="$1" sudo_cmd="${2:-}"
  if [ -n "$sudo_cmd" ]; then
    $sudo_cmd awk '/^\[gateway\]/{g=1;next}/^\[/{g=0}g && /^[[:space:]]*bind_addr[[:space:]]*=/{print;exit}' "$cfg" 2>/dev/null | sed 's/.*= *//; s/"//g'
  else
    awk '/^\[gateway\]/{g=1;next}/^\[/{g=0}g && /^[[:space:]]*bind_addr[[:space:]]*=/{print;exit}' "$cfg" 2>/dev/null | sed 's/.*= *//; s/"//g'
  fi
}

# Show exactly what sharing would expose, and the firewall commands it implies.
# This function never changes a firewall rule; --apply-firewall is separate.
preview_sharing() {
  local cfg="$1" cfg_sudo="${2:-}" bind port
  bind="$(read_bind_addr "$cfg" "$cfg_sudo")"
  port="$(read_gateway_port "$cfg" "$cfg_sudo")"
  local local_only=0
  case "${bind%:*}" in
    ""|127.*|localhost|"[::1]") local_only=1 ;;
  esac
  if [ "$local_only" -eq 1 ]; then
    echo "[lm-swarm-install] sharing: local-only (bind ${bind:-127.0.0.1:8080}); only this host can connect"
    echo "[lm-swarm-install] auth: gateway_api_key and admin_api_key are still required"
    echo "[lm-swarm-install] no firewall rules were read or changed"
    return 0
  fi
  echo "[lm-swarm-install] sharing: ${SHARE:-lan} (bind ${bind:-0.0.0.0:8080})"
  echo "[lm-swarm-install] transport: plain HTTP on the shared network; API keys are required for every call"
  local found=0
  while IFS= read -r _cidr; do
    [ -n "$_cidr" ] || continue
    found=1
    echo "[lm-swarm-install] LAN interface: $_cidr"
  done < <(detect_lan_cidrs)
  if command -v tailscale >/dev/null 2>&1 && tailscale ip -4 >/dev/null 2>&1; then
    found=1
    echo "[lm-swarm-install] Tailscale interface: $(tailscale ip -4 | head -n1) (tailscale0)"
  fi
  [ "$found" -eq 1 ] || echo "[lm-swarm-install] no LAN or Tailscale interface detected"
  echo "[lm-swarm-install] firewall changes that sharing would need:"
  echo "[lm-swarm-install]   sudo ufw allow in on tailscale0 to any port $port proto tcp"
  while IFS= read -r _cidr; do
    [ -n "$_cidr" ] || continue
    echo "[lm-swarm-install]   sudo ufw allow from $_cidr to any port $port proto tcp"
  done < <(detect_lan_cidrs)
  if [ "$APPLY_FIREWALL" -eq 1 ]; then
    configure_linux_firewall "$cfg" "$cfg_sudo"
  else
    echo "[lm-swarm-install] no firewall changes applied (pass --apply-firewall to apply them)"
  fi
}

configure_linux_firewall() {
  local cfg="$1" cfg_sudo="${2:-}"
  local port bind
  bind="$(read_bind_addr "$cfg" "$cfg_sudo")"
  case "${bind%:*}" in
    ""|127.*|localhost|"[::1]") return 0 ;;
  esac
  port="$(read_gateway_port "$cfg" "$cfg_sudo")"

  local fw_sudo=""
  if [ "$(id -u)" -eq 0 ]; then
    fw_sudo=""
  elif [ "$MODE" = "system" ]; then
    fw_sudo="sudo"
  elif sudo -n true >/dev/null 2>&1; then
    fw_sudo="sudo -n"
  fi

  local lan_cidrs=()
  while IFS= read -r _cidr; do
    [ -n "$_cidr" ] && lan_cidrs+=("$_cidr")
  done < <(detect_lan_cidrs)

  if command -v ufw >/dev/null 2>&1; then
    local ufw_out=""
    if [ "$(id -u)" -eq 0 ] || [ -n "$fw_sudo" ]; then
      ufw_out="$($fw_sudo ufw status 2>/dev/null || true)"
    fi
    if printf '%s\n' "$ufw_out" | grep -q "^Status: active"; then
      echo "[lm-swarm-install] configuring ufw rules for TCP/$port (tailscale0 + LAN)"
      $fw_sudo ufw allow in on tailscale0 to any port "$port" proto tcp comment 'lm-swarm gateway (tailscale)' >/dev/null
      for _cidr in "${lan_cidrs[@]}"; do
        $fw_sudo ufw allow from "$_cidr" to any port "$port" proto tcp comment 'lm-swarm gateway (LAN)' >/dev/null
      done
      return 0
    elif [ "$(id -u)" -ne 0 ] && [ -z "$fw_sudo" ]; then
      echo "[lm-swarm-install] note: if ufw is active, run: sudo ufw allow in on tailscale0 to any port $port proto tcp"
      for _cidr in "${lan_cidrs[@]}"; do
        echo "[lm-swarm-install]   sudo ufw allow from $_cidr to any port $port proto tcp"
      done
      return 0
    fi
  fi

  if command -v firewall-cmd >/dev/null 2>&1; then
    local fw_state=""
    if [ "$(id -u)" -eq 0 ] || [ -n "$fw_sudo" ]; then
      fw_state="$($fw_sudo firewall-cmd --state 2>/dev/null || true)"
    fi
    if [ "$fw_state" = "running" ]; then
      echo "[lm-swarm-install] configuring firewalld rules for TCP/$port (Tailscale + LAN)"
      local changed=0
      local ts_rule="rule family=\"ipv4\" source address=\"100.64.0.0/10\" port protocol=\"tcp\" port=\"$port\" accept"
      if ! $fw_sudo firewall-cmd --permanent --query-rich-rule="$ts_rule" >/dev/null 2>&1; then
        $fw_sudo firewall-cmd --permanent --add-rich-rule="$ts_rule" >/dev/null
        changed=1
      fi
      local ts_zone
      ts_zone="$($fw_sudo firewall-cmd --get-zone-of-interface=tailscale0 2>/dev/null || true)"
      if [ -n "$ts_zone" ] && ! $fw_sudo firewall-cmd --zone="$ts_zone" --permanent --query-port="${port}/tcp" >/dev/null 2>&1; then
        $fw_sudo firewall-cmd --zone="$ts_zone" --permanent --add-port="${port}/tcp" >/dev/null
        changed=1
      fi
      for _cidr in "${lan_cidrs[@]}"; do
        local lan_rule="rule family=\"ipv4\" source address=\"$_cidr\" port protocol=\"tcp\" port=\"$port\" accept"
        if ! $fw_sudo firewall-cmd --permanent --query-rich-rule="$lan_rule" >/dev/null 2>&1; then
          $fw_sudo firewall-cmd --permanent --add-rich-rule="$lan_rule" >/dev/null
          changed=1
        fi
      done
      if [ "$changed" -eq 1 ]; then
        $fw_sudo firewall-cmd --reload >/dev/null
      fi
      return 0
    elif [ "$(id -u)" -ne 0 ] && [ -z "$fw_sudo" ]; then
      echo "[lm-swarm-install] note: if firewalld is active, run: sudo firewall-cmd --permanent --add-rich-rule='rule family=\"ipv4\" source address=\"100.64.0.0/10\" port protocol=\"tcp\" port=\"$port\" accept' && sudo firewall-cmd --reload"
    fi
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
      if [ -f "${HOME}/.cargo/bin/lm-swarm" ] && [ -w "${HOME}/.cargo/bin/lm-swarm" ]; then
        install -m 755 "$BINARY" "${HOME}/.cargo/bin/lm-swarm"
      fi
      # The daemon serves the built console at / and finds it here.
      UI_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/lm-swarm/frontend"
      if [ -d "$ROOT/frontend/dist" ]; then
        mkdir -p "$UI_DIR"
        cp -a "$ROOT/frontend/dist/." "$UI_DIR/"
      fi
      init_config_if_missing "$BIN_DIR/lm-swarm" "$CONFIG" "" "600"
      configure_toml "$CONFIG" "" "600" ""
      CONFIG="$(cd "$(dirname "$CONFIG")" && pwd)/$(basename "$CONFIG")"
      # The user unit waits for network-online and tailscaled, then restarts
      # itself after a crash (Restart=always, RestartSec=3, no start limit).
      render_unit "$USER_UNIT_SOURCE" "$UNIT_DIR/lm-swarm.service" "$BIN_DIR/lm-swarm" "$CONFIG"
      preview_sharing "$CONFIG" ""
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
      if [ -d "$ROOT/frontend/dist" ]; then
        sudo mkdir -p /usr/local/share/lm-swarm/frontend
        sudo cp -a "$ROOT/frontend/dist/." /usr/local/share/lm-swarm/frontend/
      fi

      echo "[lm-swarm-install] writing config"
      init_config_if_missing "$OPT_DIR/lm-swarm" "$CONFIG" "sudo" "640"
      configure_toml "$CONFIG" "sudo" "640" "root:lm-swarm"
      sudo chown root:lm-swarm "$CONFIG"
      sudo chmod 640 "$CONFIG"

      preview_sharing "$CONFIG" "sudo"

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
    echo "[lm-swarm-install] writing config"
    init_config_if_missing /opt/lm-swarm/lm-swarm "$CONFIG" "sudo" "600"
    configure_toml "$CONFIG" "sudo" "600" "lm-swarm:staff"
    preview_sharing "$CONFIG" "sudo"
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
