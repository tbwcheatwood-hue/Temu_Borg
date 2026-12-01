# Configuration reference

Config file: `lm-swarm.toml` (TOML). Defaults written with `--init-config`.

```toml
[node]
name = "lm-swarm-node"                 # node display name
listen_addr = "0.0.0.0:9100"           # swarm control + discovery listen
manual_peers = []                      # e.g. ["10.0.0.5:9100", "tailscale-ip:9100"]
bind_interface = null                  # optional network interface name

[gateway]
bind_addr = "0.0.0.0:8080"             # OpenAI-compatible endpoint
openai_prefix = "/v1"
request_timeout_secs = 300
max_request_body_bytes = 16777216

[discovery]
enabled = true
broadcast_port = 9101
m_dns_port = 5353
broadcast_interval_secs = 5
peer_timeout_secs = 30
probe_timeout_ms = 5000

[scheduling]
profile = "balanced"                   # performance-first|lowest-latency|balanced|vram-conservation|model-affinity|manual
concurrency_limit_per_node = 4
excluded_nodes = []
manual_priorities = []                 # [{ node_id = "...", priority = 5 }]

[vram]
safety_margin_bytes = 2147483648       # 2 GiB
reserve_bytes = 1073741824             # 1 GiB
load_timeout_secs = 300
unload_timeout_secs = 120
oom_protection = true

[auth]
enabled = false
gateway_api_key = null
admin_api_key = null
trusted_nodes = []
require_pairing = true

[hardware]
enabled = true
telemetry_interval_ms = 1000
gpu_temperature_limit_c = null

[telemetry]
enabled = true
interval_ms = 1000
ws_path = "/telemetry"
```

Configuration is validated before application; invalid values abort startup. Changes persist in SQLite and survive daemon restarts.
