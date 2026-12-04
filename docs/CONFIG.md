# Configuration reference

`lm-swarm --init-config` writes `lm-swarm.toml`. Missing keys added in later versions use their defaults. Invalid values abort startup.

```toml
[node]
name = "lm-swarm-node"
data_dir = null                         # CLI --data-dir overrides this
inference_port = 1234                   # LM Studio port advertised to peers

[gateway]
bind_addr = "127.0.0.1:8080"           # loopback until you choose a LAN address
request_timeout_secs = 300
max_request_body_bytes = 16777216
rate_limit_rps = 0                      # 0 disables the /v1 limiter
tls_cert = null                         # both empty: plaintext
tls_key = null                          # both set and readable: HTTPS
allow_plaintext_lan = false             # required to bind a non-loopback address without TLS

[discovery]
enabled = true
broadcast_port = 9101                   # UDP beacon port, not the gateway
broadcast_interval_secs = 5
peer_timeout_secs = 30
probe_timeout_ms = 3000
mdns = false
manual_peers = []                       # ["10.0.0.5:8080", "gamingpc.tail1234.ts.net:8080"]
multicast = true                        # IPv4/IPv6 multicast alongside subnet broadcasts
multicast_v4_addr = "239.255.91.1"      # IPv4 multicast group when multicast = true
multicast_v6_addr = "ff02::9101"        # IPv6 link-local multicast group
ipv6 = true                             # IPv6 discovery and endpoint support
allowed_interfaces = []                 # empty allows all non-virtual LAN interfaces
allowed_subnets = []                    # empty allows private/link-local/loopback/Tailscale CGNAT
allow_non_private = false               # allow non-private IPs when allowed_subnets is empty
max_packets_per_sec_per_ip = 20         # discovery UDP rate limit per source IP (0 = off)
link_probe_interval_secs = 60           # interval between active TCP link quality probes
route_switch_cooldown_secs = 15         # minimum cooldown between healthy route switches
route_hysteresis_margin = 0.12          # minimum score gain to switch healthy routes
enable_arp_awareness = false            # read-only local ARP awareness in diagnostics
tailscale_enabled = true                # poll `tailscale status --json` when tailscale is present
tailscale_poll_interval_secs = 30       # Tailscale peer poll interval in seconds
tailscale_peer_port = null              # null uses gateway.bind_addr port (default 8080)

[scheduling]
profile = "balanced"                    # performance-first | lowest-latency | balanced
                                        # vram-conservation | model-affinity | manual
concurrency_limit_per_node = 4
excluded_nodes = []
manual_priorities = []                  # [{ node_id = "<64 hex>", priority = 5 }]

[vram]
safety_margin_bytes = 2147483648
load_timeout_secs = 300
unload_timeout_secs = 120
ram_reserve_bytes = 0                   # 0 means 2 GiB left for the OS. Spill uses lms --gpu ratio only when RAM is measured.

[auth]
enabled = true
gateway_api_key = "<generated>"
admin_api_key = "<generated>"
trusted_nodes = []

[hardware]
telemetry_interval_ms = 1000

[llama]
enabled = false                         # optional llama.cpp backend, not LM Studio
server_bin = null
rpc_bin = null
rpc_port = 0                            # 0 does not start rpc-server
listen_port = 18080
draft_model = null                      # unused until a measured tokens/sec benefit exists
model_dir = null                        # required existing directory when enabled

[tools]
enabled = true
workspace = null                        # null uses <data_dir>/agent-workspace
max_turns = 40
max_tool_calls = 80
max_identical = 3
max_format_retries = 3
max_output_tokens = 4096
command_timeout_secs = 180
max_output_bytes = 65536
max_write_bytes = 1000000
bubblewrap = true
allow_host_shell = false               # host commands only when bubblewrap is missing and this is true
denied_permissions = []                 # fs.read, fs.write, process.exec, mcp
enabled_capabilities = []               # empty allows file, code, qr, mcp
ollama_base = "http://127.0.0.1:11434"
openai_base = null                      # OpenAI-compatible origin, no /v1 suffix

[tools.capability_overrides]
# "model-id" = "assisted"               # native or assisted; wins over a probe

[orchestrator]
enabled = true
mode = "automatic"                      # automatic | direct | swarm | consensus | resource-saver
max_parallel = 2
max_tokens_per_agent = 8192
max_turns_per_agent = 8
max_delegation_depth = 3
max_retries = 2
agent_timeout_secs = 120
repetition_ngram = 4
repetition_threshold = 0.6
temp_limit_celsius = 85
temp_resume_celsius = 75
power_limit_watts = 0                   # 0 disables the power trip
vram_safety_margin_bytes = 536870912    # replaced at startup by [vram] safety_margin_bytes
min_judge_passes = 2
max_reassessment_rounds = 1
kv_bytes_per_token = 2048               # admission estimate, not a measurement
multi_gpu_backend = false               # true only after that backend is validated
breaker_cooldown_secs = 30
context_chars = 12000

[ide]
workspace_dir = null                    # null uses <data_dir>/ide-workspace
allow_remote = false                    # true allows non-loopback /api/fs/* and /api/terminal (env: LM_SWARM_IDE_ALLOW_REMOTE)
```

`--init-config` fills both API keys, leaves auth on, binds `127.0.0.1:8080`, and sets the file mode to `0600`. `services/install.sh`, `services/windows/install-lm-swarm.ps1`, and `launch.sh` default newly initialized configs to `0.0.0.0:8080` with `allow_plaintext_lan = true` and configure local/Tailscale firewall rules (pass `--loopback` on Linux/macOS or `-Loopback` on Windows to keep `127.0.0.1:8080` and skip firewall changes). Installers also accept `--seed` / `-Seed`, `--gateway-key` / `-GatewayKey`, and `--admin-key` / `-AdminKey`. `node.inference_port` defaults to `1234` and is what peers are told to call for LM Studio.

`gateway.tls_cert` and `gateway.tls_key` must both be set to readable PEM files, or both be empty. One of them, or a missing file, refuses to start. The daemon does not generate certificates.

`discovery.manual_peers` entries accept `ip:port`, `[ipv6]:port`, or MagicDNS/DNS `host:port` (e.g. `livingroom-ms-7e51:8080`, `gamingpc.tail1234.ts.net:8080`) where the port is that peer's gateway port. Accidental `http://`/`https://` prefixes and trailing slashes are stripped. Listing an address does not trust it.

Tailscale auto-discovery is enabled by default (`discovery.tailscale_enabled = true`, `discovery.tailscale_poll_interval_secs = 30`, `discovery.tailscale_peer_port = null`). Environment overrides `LM_SWARM_TAILSCALE_ENABLED`, `LM_SWARM_TAILSCALE_POLL_INTERVAL_SECS`, and `LM_SWARM_TAILSCALE_PEER_PORT` take precedence at startup. If `tailscale` is absent or stopped, the daemon logs once and backs off cleanly.

`ide.allow_remote` defaults to `false`, restricting `/api/fs/*` and `/api/terminal` to loopback clients (`127.0.0.1` / `::1`) even when `gateway.bind_addr` is `0.0.0.0:8080`. Set `ide.allow_remote = true` or `LM_SWARM_IDE_ALLOW_REMOTE=true` to opt in to remote IDE access.

`llama.enabled` does not turn on speculative decoding or distributed inference by itself. See `docs/LIMITATIONS.md`.

`tools` is local. A missing `[tools]` table keeps the defaults above. MCP servers are `[[tools.mcp]]` tables with `name`, `transport` (`stdio` or `http`), `command`, `args`, and `url`. See `docs/TOOLS.md`.

A missing `[orchestrator]` table keeps the defaults above. `mode = "automatic"` leaves a short chat on the existing streaming path and plans a workflow only when the prompt looks like a multi-step task. `direct` always uses the existing path. `multi_gpu_backend` does not turn two cards into one VRAM pool. See `docs/ORCHESTRATOR.md`.
