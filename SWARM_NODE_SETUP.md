# Temu Borg (`lm-swarm`) Multi-Node Tailscale Setup

This guide configures Linux (Ubuntu) and Windows 11 worker/coordinator nodes over Tailscale (`100.64.0.0/10` / MagicDNS) with LM Studio or Ollama, anti-thrash VRAM guards, and distributed MCP servers.

---

## 1. Local Inference Backend Setup

### Option A: LM Studio (Default `:1234`)
Start the headless LM Studio server bound to all interfaces with CORS enabled (or localhost if only `:8080` proxy is exposed over Tailscale):

```bash
lms server start --bind 0.0.0.0 --cors
```

Verify loaded models:

```bash
lms status
curl -s http://127.0.0.1:1234/v1/models
```

### Option B: Ollama (Optional `:11434`)
Bind Ollama so `lm-swarm` (and optional LAN/Tailscale tools) can reach it:

**Ubuntu Linux (systemd override):**
```bash
sudo systemctl edit ollama.service
# Add under [Service]:
# Environment="OLLAMA_HOST=0.0.0.0"
sudo systemctl daemon-reload && sudo systemctl restart ollama
```

**Windows 11 (PowerShell):**
```powershell
[Environment]::SetEnvironmentVariable("OLLAMA_HOST", "0.0.0.0", "User")
# Restart Ollama from the system tray, then point lm-swarm to http://127.0.0.1:11434/v1
```

---

## 2. Firewall Rules (Scoped to Tailscale)

### Ubuntu Linux (UFW)
Allow `lm-swarm` (`8080/tcp`) and LM Studio (`1234/tcp`) strictly on the `tailscale0` interface:

```bash
sudo ufw allow in on tailscale0 to any port 8080,1234 proto tcp
sudo ufw reload
sudo ufw status verbose
```

### Windows 11 (PowerShell — Run as Administrator)
Allow inbound TCP `8080` and `1234` strictly from the Tailscale CGNAT range (`100.64.0.0/10`):

```powershell
New-NetFirewallRule -DisplayName "LM-Swarm Tailscale Gateway" `
  -Direction Inbound -Protocol TCP -LocalPort 8080,1234 `
  -RemoteAddress 100.64.0.0/10 -Action Allow -Profile Any
```

---

## 3. Sample Worker Configuration (`lm-swarm.toml`)

Place at `~/.config/lm-swarm/lm-swarm.toml` (Linux) or `%APPDATA%\lm-swarm\lm-swarm.toml` (Windows), or pass `--config path/to/lm-swarm.toml`:

```toml
[node]
name = "worker-gpu-01"
inference_port = 1234
# Optional: override for Ollama or custom OpenAI-compatible server:
# inference_url = "http://127.0.0.1:11434/v1"

[gateway]
bind_addr = "0.0.0.0:8080"
allow_plaintext_lan = true
proxy_via_gateway = true
request_timeout_secs = 300
max_request_body_bytes = 16777216

[discovery]
enabled = true
broadcast_port = 9101
broadcast_interval_secs = 5
peer_timeout_secs = 30
probe_timeout_ms = 2000
tailscale_enabled = true
tailscale_poll_interval_secs = 30
manual_peers = ["100.69.206.36:8080"]

[scheduling]
profile = "model-affinity"
concurrency_limit_per_node = 1
vram_floor_percent = 15.0
vram_floor_min_mb = 1536
warm_wait_window_ms = 5000
excluded_nodes = []
manual_priorities = []

[vram]
safety_margin_bytes = 2147483648
load_timeout_secs = 300
unload_timeout_secs = 120
model_swap_cooldown_secs = 120

[auth]
enabled = true
gateway_api_key = "REPLACE_WITH_SHARED_GATEWAY_KEY"
admin_api_key = "REPLACE_WITH_SHARED_ADMIN_KEY"
trusted_nodes = []

[hardware]
enabled = true
telemetry_interval_ms = 1000

[tools]
enabled = true
allow_host_shell = false
command_timeout_secs = 30

# Example stdio MCP server exposed across the swarm via /api/mcp/tools
[[tools.mcp]]
name = "filesystem"
transport = "stdio"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/workspace"]
permission_tier = "read_only"
timeout_secs = 30
max_output_bytes = 32768
tool_tiers = { write_file = "mutating", edit_file = "mutating" }

# Example HTTP/SSE MCP server
[[tools.mcp]]
name = "repo-search"
transport = "http"
url = "http://127.0.0.1:8765/mcp"
permission_tier = "read_only"
timeout_secs = 30
```

---

## 4. Starting the Daemon & Frontend

```bash
# Start Rust daemon
cd daemon && cargo run --release -- --config ../lm-swarm.toml

# Start Vite + React UI (accessible over Tailscale on :5173)
cd frontend && npm install && npm run dev -- --host 0.0.0.0
```
