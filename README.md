<p align="center">
  <img src="assets/temu-borg.png" alt="Temu Borg emblem" width="112" />
</p>

<h1 align="center">Temu Borg</h1>

<p align="center">
  <strong>LM Studio Native LAN AI Swarm Orchestrator, Multi-Path Peer Mesh &amp; OpenAI-Compatible Gateway</strong>
</p>

<p align="center">
  Discover authorized machines automatically across Ethernet, Wi-Fi, IPv4, IPv6, mDNS, and Tailscale — monitor real link quality in real time, broker per-GPU VRAM safely, and route OpenAI-compatible inference and multi-agent workflows across your LAN without cloud dependencies.
</p>

---

## Table of Contents

- [Visual Tour & Live Console](#visual-tour--live-console)
- [System Architecture](#system-architecture)
- [Multi-Protocol LAN Discovery & Multi-Path Connectivity](#multi-protocol-lan-discovery--multi-path-connectivity)
- [Link Quality Monitoring & Availability States](#link-quality-monitoring--availability-states)
- [Scheduling, Per-GPU VRAM Brokering & Orchestrator](#scheduling-per-gpu-vram-brokering--orchestrator)
- [Security Model](#security-model)
- [Quick Start & Installation](#quick-start--installation)
- [Configuration Reference](#configuration-reference)
- [API Reference](#api-reference)
- [Testing & Verification](#testing--verification)
- [Directory Structure](#directory-structure)
- [Known Limitations](#known-limitations)
- [Roadmap](#roadmap)
- [License](#license)

---

## Visual Tour & Live Console

Every machine running LM Studio runs the `lm-swarm` Rust daemon (`daemon/`). Clients connect to one OpenAI-compatible gateway (`:8080/v1`), while the Vite + React operator console (`frontend/`, `:5173`) streams real-time hardware thermals, per-GPU VRAM, link quality, and orchestrated workflows.

### Operator Console (Desktop & Responsive Narrow View)

The top bar displays gateway health, CPU temperature/fan speed (`k10temp` / `coretemp` / `hwmon`), each GPU individually (temperature, fan percent, utilization, and used vs. total VRAM), and measured system RAM (`sysinfo`) alongside LM Studio's GPU offload mode (`gpu ratio` when `lms load --gpu` supports an offload ratio). Cards are never summed into one pool, and missing sensors stay blank rather than invented.

![Temu Borg console on a wide window, with per-GPU VRAM, measured RAM, run mode, and agent tools](docs/images/ui-desktop.png)

When resized to a narrow window, the telemetry header, GPU cards, and control panes reflow cleanly into stacked rows:

![Temu Borg console on a narrow window](docs/images/ui-narrow.png)

### Swarm Node Overview & Telemetry Dashboard

The console monitors discovered and trusted peers, connection state, link class/quality, model load state, role assignments, and scheduling profiles (`performance-first`, `lowest-latency`, `balanced`, `vram-conservation`, `model-affinity`, `manual`):

![Swarm node and telemetry dashboard](docs/images/dashboard.png)

### Agent Tools, Sandboxed Execution & Inline Artifacts

Run modes include `automatic`, `direct`, `swarm`, `consensus`, and `resource-saver`. Direct mode with tools calls `POST /v1/agent/completions`, while orchestrated modes call `POST /orchestrator/tasks` with shared sandboxed tool loops (Bubblewrap jail + stdio/HTTP MCP servers). Verified workspace artifacts (such as generated QR PNGs from `GET /v1/workspace/qr-<hex>.png`) render directly beneath the assistant message:

![A QR request in the chat. The reply names the PNG, and the picture is shown under it.](docs/images/chat-qr.png)

### Safe VRAM Brokering & Refusal Transparency

Before proxying an inference request, the target node's `VramBroker` checks per-GPU free VRAM minus `vram.safety_margin_bytes`. Idle models can be evicted safely, active serving models are never interrupted, and models that exceed safe GPU + measured RAM headroom produce an explicit refusal rather than crashing LM Studio:

![Explicit VRAM broker refusal when a model exceeds safe GPU/memory headroom](docs/images/broker-refusal.png)

---

## System Architecture

![Temu Borg Architecture Overview](docs/images/architecture-overview.svg)

Temu Borg cleanly separates four cooperating planes inside `lm-swarm-daemon`:

1. **Control Plane ([`control/swarm.rs`](daemon/src/control/swarm.rs))**: Multi-protocol discovery, Ed25519 identity & trust management, multi-path endpoint registry (`1 NodeId -> N PeerEndpoints`), concurrent heartbeat monitoring, weighted scheduling (`control/scheduler.rs`), per-node VRAM brokering (`control/vram_broker.rs`), and SQLite WAL persistence (`store.rs`).
2. **Data Plane ([`data/gateway.rs`](daemon/src/data/gateway.rs), [`data/routing.rs`](daemon/src/data/routing.rs), [`data/streaming.rs`](daemon/src/data/streaming.rs))**: OpenAI-compatible `/v1/chat/completions`, `/v1/embeddings`, and `/v1/models` endpoints, SSE pass-through streaming, per-IP token-bucket rate limiting, and connection-phase-only failover across backup peer endpoints.
3. **Orchestrator & Tools ([`orchestrator/`](daemon/src/orchestrator/mod.rs), [`tools/`](daemon/src/tools/mod.rs), [`mcp/`](daemon/src/mcp/mod.rs))**: DAG task planning, per-GPU admission control, multi-judge consensus, autonomous circuit breakers (thermal, RAM pressure, token/turn/repetition budgets, and per-node network availability), plus sandboxed agent tools and MCP integration.
4. **Integrated IDE & Telemetry ([`ide/`](daemon/src/ide/mod.rs), [`telemetry.rs`](daemon/src/telemetry.rs))**: Jailed workspace file explorer/editor, admin-authenticated PTY terminal WebSocket, and non-blocking WebSocket `/telemetry` fan-out.

---

## Multi-Protocol LAN Discovery & Multi-Path Connectivity

![Multi-Protocol LAN Discovery and Multi-Path Failover](docs/images/multipath-discovery.svg)

Temu Borg treats each physical computer as **one logical `NodeId`** (`SHA-256(Ed25519 public key)`) capable of advertising and maintaining **multiple independently monitored network endpoints** (Ethernet, Wi-Fi, IPv4, IPv6, routed LAN, and Tailscale).

### Discovery Protocols

| Protocol | Module | Behavior & Resilience |
|---|---|---|
| **UDP Subnet Broadcast** | [`discovery/beacon.rs`](daemon/src/discovery/beacon.rs) | Enumerates active local interfaces via `libc::getifaddrs`, classifies adapters (`Ethernet`, `Wifi`, `Loopback`, `Virtual`, `RoutedLan`), skips virtual/loopback NICs, and sends signed beacons to every eligible directed subnet broadcast plus `255.255.255.255`. |
| **IPv4 & IPv6 Multicast** | [`discovery/beacon.rs`](daemon/src/discovery/beacon.rs) | Joins `discovery.multicast_v4_addr` (`239.255.91.1`, TTL=1) per eligible IPv4 interface and sends via `IP_MULTICAST_IF` per adapter; binds IPv6 (`IPV6_V6ONLY`, HOPS=1) to `discovery.multicast_v6_addr` (`ff02::9101`) per interface index when IPv6 is enabled. |
| **mDNS / DNS-SD** | [`discovery/mdns.rs`](daemon/src/discovery/mdns.rs) | Optional `_lm-swarm._tcp.local.` advertisement & browse (`discovery.mdns = true`). Refreshes TXT beacons every 45s before the 120s replay window expires, falls back to `fetch=1` + `GET /api/node/identity` when model lists exceed TXT size limits, handles `ServiceRemoved` per endpoint, and shuts down cleanly. |
| **Tailscale Auto-Discovery** | [`discovery/tailscale.rs`](daemon/src/discovery/tailscale.rs) | Enabled by default (`discovery.tailscale_enabled = true`). Polls `tailscale status --json` every 30s (`5s` timeout), skips `Self` and offline peers, probes online `100.64.0.0/10` peers at `/api/node/identity` (`2s` connect timeout, bounded concurrency), and backs off cleanly when `tailscale` is absent or stopped. |
| **Manual Peers & Direct API** | [`lib.rs`](daemon/src/lib.rs), [`data/gateway.rs`](daemon/src/data/gateway.rs) | Periodic refresh of `discovery.manual_peers` (`ip:port`, `[ipv6]:port`, or MagicDNS `host:port`) and operator `POST /api/nodes/add` / `POST /api/nodes/{id}/endpoints` against `GET /api/node/identity`. |
| **ARP Neighbor Awareness** | [`discovery/interfaces.rs`](daemon/src/discovery/interfaces.rs) | Optional read-only `/proc/net/arp` awareness (`discovery.enable_arp_awareness = true`) exposed in `GET /api/network/diagnostics`, strictly filtered by `SubnetFilter`. Never implies authorization. |

### Resilient Supervisors & Multi-Path Mechanics
- **Automatic Recovery**: `run_udp_supervisor`, `run_mdns_supervisor`, and `run_tailscale_supervisor` wrap discovery loops with bounded exponential backoff so port conflicts, transient interface outages, or an absent/stopped `tailscale` daemon never crash the daemon.
- **No Duplicate Nodes**: Discovering the same peer simultaneously over Ethernet, Wi-Fi, IPv4, IPv6, mDNS, or Tailscale updates endpoints under one `NodeInfo` (`MAX_PEERS = 256`, `MAX_ENDPOINTS_PER_PEER = 8`) and persists verified paths in SQLite (`peer_endpoints`).
- **UDP Timeout Tolerance**: If UDP beacons temporarily drop while TCP `/api/node/status` heartbeats remain healthy, the peer stays `Connected` and schedulable.
- **DHCP & New-Interface Transitions**: Unverified address changes on trusted peers are held as `Candidate` (`pending_address`) until verified cryptographically via signed `/api/node/status` or explicit operator acceptance (`reconnect` / `POST /api/nodes/{id}/endpoints`).
- **Hysteresis & Safe Failover**: `select_best_route` ([`link/multipath.rs`](daemon/src/link/multipath.rs)) enforces a configurable cooldown (`route_switch_cooldown_secs`, default `15s`) and score margin (`route_hysteresis_margin`, default `0.12`) to prevent flapping, while immediately triggering emergency failover if the active path fails 2 probes or drops below threshold. Data-plane proxying retries backup endpoints **strictly on TCP connect failure** (`e.is_connect()`), guaranteeing zero duplicate request execution once any request connects.

---

## Link Quality Monitoring & Availability States

![Continuous Link Quality Monitoring and Peer Availability Lifecycle](docs/images/link-quality-lifecycle.svg)

Every endpoint maintains an independent 32-sample sliding window ([`EndpointQualityTracker`](daemon/src/link/quality.rs)) fed by concurrent [`HeartbeatMonitor`](daemon/src/control/heartbeat_monitor.rs) checks and non-blocking [`TcpLinkProber`](daemon/src/link/probe.rs) measurements:

- **Observed Metrics**: Median / min / max RTT (`ms`), mean-difference jitter (`ms`), packet loss ratio (`0.0..=1.0`), TCP connect time, signed heartbeat RTT, 1 MiB `/api/node/probe` upload throughput (`Mbps`), availability ratio, and flap-penalized stability score. Unmeasured dimensions are omitted from scoring — never fabricated.
- **Link Quality Tiers (`LinkQualityTier`)**:
  - `excellent`: `quality_score >= 0.85`, `rtt <= 5 ms`, `loss <= 1%`, `jitter <= 2 ms`
  - `good`: `quality_score >= 0.65`, `rtt <= 25 ms`, `loss <= 5%`, `jitter <= 10 ms`
  - `fair`: `quality_score >= 0.40`, `rtt <= 100 ms`, `loss <= 15%`
  - `poor`: active link with elevated latency, jitter, or packet loss
  - `unavailable`: unmeasured (`sample_count == 0`), `>= 3` consecutive failures, or `>= 80%` loss
- **Granular Swarm Availability (`PeerAvailability`)**:
  - `healthy` · `failover_active` (running on verified backup path) · `degraded` · `temporarily_unreachable` (1–2 missed probes, not prematurely evicted) · `not_accepting_workloads` (connected but paused via `POST /api/nodes/{id}/workloads`) · `unavailable` (suspended or `>= 3` failures; trips `node:<id>` orchestrator breaker).

---

## Scheduling, Per-GPU VRAM Brokering & Orchestrator

The scheduler ([`control/scheduler.rs`](daemon/src/control/scheduler.rs)) scores trusted, execution-ready nodes across model load state, free VRAM, VRAM fit, active queue depth, GPU utilization, historical tokens/sec, node health, measured RTT, jitter, packet loss, throughput, composite link quality, CPU utilization, GPU temperature, and manual priority:

| Profile | Bias |
|---|---|
| `performance-first` | Throughput, link bandwidth, free VRAM, and GPU load |
| `lowest-latency` | Measured link RTT/quality and already-loaded models |
| `balanced` | Throughput, link quality, health, and hardware samples together |
| `vram-conservation` | Free VRAM and model fit ahead of speed |
| `model-affinity` | Keep requests on the node where the model is already hot |
| `manual` | Operator weights in `scheduling.manual_priorities` |

- **Per-GPU Admission & VRAM Broker**: `vram.safety_margin_bytes` (default `2 GiB`) is enforced per card. Idle models may be unloaded (`lms unload`), active models are protected, and system RAM offload (`lms load --gpu <ratio>`) is used only when `sysinfo` measures enough free RAM above `vram.ram_reserve_bytes`.
- **Orchestrator**: In `automatic` mode, simple prompts stay on the fast direct streaming path; multi-step prompts, `swarm/orchestrate`, or explicit modes (`swarm`, `consensus`, `resource-saver`) run a DAG with judge consensus, per-GPU budgets, and circuit breakers. See [`docs/ORCHESTRATOR.md`](docs/ORCHESTRATOR.md) and [`docs/TOOLS.md`](docs/TOOLS.md).

---

## Security Model

- **Discovery != Trust**: Receiving a valid signed UDP/mDNS/Tailscale beacon never authorizes a peer to execute workloads or call node lifecycle routes. Peers stay `unknown` until explicitly approved via `POST /api/nodes/{id}/trust`, `POST /api/nodes/{id}/connect`, or `auth.trusted_nodes`. `revoked` peers are dropped and ignored across restarts.
- **Cryptographic Identity**: Every node owns an Ed25519 keypair (`NodeId = SHA-256(pub_key)`). Beacons carry a signature and timestamp (`<= 120s` skew, replay-cached). Node-to-node API requests carry Ed25519 signatures over method, path, SHA-256 body hash, timestamp (`<= 60s`), and nonce.
- **Observed Address Wins**: Beacons contain no IP field; peers always record the packet/socket source IP and ignore unverified IP changes on trusted nodes until verified.
- **Pre-Parse Flood & Boundary Guards**: UDP discovery drops packets `> 16 KiB`, unauthorized subnets (`SubnetFilter`, blocking public/Teredo/6to4 IPs unless explicitly configured), and per-IP floods (`max_packets_per_sec_per_ip`) **before** JSON parsing or signature verification. API keys and secrets are never emitted in discovery beacons.
- **Gateway Transport & Auth Separation**: Separate `gateway_api_key` (`/v1`, `/orchestrator`, `/telemetry`) and `admin_api_key` (`/api/*`, `/ide/*`). Non-loopback binds refuse to start without TLS (`gateway.tls_cert` + `gateway.tls_key`) unless `gateway.allow_plaintext_lan = true`. See [`docs/SECURITY.md`](docs/SECURITY.md).

---

## Quick Start & Installation

### 1. Build the Daemon & Frontend

```bash
# Build optimized release binary
cargo build --release

# Build frontend production bundle (optional for dev; required for preview/static)
cd frontend
npm install
npm run build
cd ..
```

### 2. Initialize Config & Run Manually

```bash
./target/release/lm-swarm --init-config lm-swarm.toml
./target/release/lm-swarm --config lm-swarm.toml
```

Verify the running daemon:

```bash
curl http://127.0.0.1:8080/health
curl http://127.0.0.1:8080/v1/models -H "Authorization: Bearer <gateway_api_key>"
```

### 3. Install as a Service

Installers default new configs to `0.0.0.0:8080` (`allow_plaintext_lan = true`) and idempotently open the gateway port for Tailscale + LAN (`ufw`/`firewalld` on Linux, Windows Defender Firewall on Windows). Pass `--loopback` (or `-Loopback` on Windows) to bind `127.0.0.1:8080` and skip firewall changes.

```bash
# Linux (current user systemd service — sees desktop user's `lms` CLI & LM Studio)
services/install.sh --user --config lm-swarm.toml

# Linux (user service with shared swarm keys and a Tailscale/MagicDNS seed peer)
services/install.sh --user --seed gamingpc.tail1234.ts.net:8080 --gateway-key <gw> --admin-key <admin>

# Linux (system-wide systemd service as `lm-swarm` user, binary in /opt/lm-swarm)
services/install.sh

# Linux (keep loopback-only bind without touching firewall rules)
services/install.sh --user --loopback

# Desktop console launcher (starts daemon + Vite UI and opens browser)
./launch.sh
```

```powershell
# Windows (elevated PowerShell; WinSW beside script; opens Tailscale 100.64.0.0/10 + LAN firewall rules)
.\services\windows\install-lm-swarm.ps1 -Seed "livingroom-ms-7e51:8080" -GatewayKey "<gw>" -AdminKey "<admin>"

# Windows (opt out to loopback-only bind without firewall changes)
.\services\windows\install-lm-swarm.ps1 -Loopback
```

- **macOS**: `services/install.sh` installs the launchd plist (`services/macos/io.lmswarm.node.plist`) and accepts `--loopback`, `--seed`, `--gateway-key`, and `--admin-key`.
- **Windows**: Requires MSVC linker + Windows SDK `.lib` files (or `lld-link` + SDK) and [WinSW](https://github.com/winsw/winsw/releases) (`winsw.exe`) alongside `services/windows/install-lm-swarm.ps1`. Compatible with PowerShell 5.1 and PowerShell 7.

### 4. Connect Clients (OpenAI SDK / Continue / Cline / Open WebUI)

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://<swarm-ip>:8080/v1",
    api_key="<gateway_api_key>",
)
resp = client.chat.completions.create(
    model="swarm/coder",  # or any discovered model id
    messages=[{"role": "user", "content": "hello"}],
    stream=True,
)
```

---

## Configuration Reference

`lm-swarm --init-config lm-swarm.toml` writes a private (`0600`) config with generated API keys. Missing keys added in newer releases automatically fall back to defaults (preserving compatibility with existing configs). See [`docs/CONFIG.md`](docs/CONFIG.md) for all sections (`[tools]`, `[orchestrator]`, `[ide]`).

```toml
[node]
name = "lm-swarm-node"
data_dir = null                         # CLI --data-dir overrides this
inference_port = 1234                   # local LM Studio port advertised to peers

[gateway]
bind_addr = "127.0.0.1:8080"            # loopback until you choose a LAN address
request_timeout_secs = 300
max_request_body_bytes = 16777216       # 16 MiB
rate_limit_rps = 0                      # 0 disables /v1 per-IP limiter
tls_cert = null
tls_key = null
allow_plaintext_lan = false             # required to bind non-loopback without TLS

[discovery]
enabled = true
broadcast_port = 9101                   # UDP discovery port (not gateway port)
broadcast_interval_secs = 5
peer_timeout_secs = 30
probe_timeout_ms = 3000
mdns = false                            # _lm-swarm._tcp.local.
manual_peers = []                       # ["10.0.0.5:8080", "gamingpc.tail1234.ts.net:8080"]
multicast = true                        # IPv4 + IPv6 multicast alongside subnet broadcasts
multicast_v4_addr = "239.255.91.1"
multicast_v6_addr = "ff02::9101"
ipv6 = true
allowed_interfaces = []                 # empty = all non-virtual LAN interfaces
allowed_subnets = []                    # empty = private / link-local / loopback / Tailscale CGNAT
allow_non_private = false
max_packets_per_sec_per_ip = 20         # 0 disables UDP flood rate limiter
link_probe_interval_secs = 60
route_switch_cooldown_secs = 15
route_hysteresis_margin = 0.12
enable_arp_awareness = false            # read-only /proc/net/arp in diagnostics
tailscale_enabled = true                # poll `tailscale status --json` when tailscale is present
tailscale_poll_interval_secs = 30       # LM_SWARM_TAILSCALE_POLL_INTERVAL_SECS overrides
tailscale_peer_port = null              # null uses gateway port (8080); LM_SWARM_TAILSCALE_PEER_PORT overrides

[scheduling]
profile = "balanced"                    # performance-first | lowest-latency | balanced
                                        # vram-conservation | model-affinity | manual
concurrency_limit_per_node = 4
excluded_nodes = []
manual_priorities = []                  # [{ node_id = "<64 hex>", priority = 5 }]

[vram]
safety_margin_bytes = 2147483648        # 2 GiB
load_timeout_secs = 300
unload_timeout_secs = 120
ram_reserve_bytes = 0                   # 0 leaves 2 GiB for the OS

[auth]
enabled = true
gateway_api_key = "<generated>"
admin_api_key = "<generated>"
trusted_nodes = []

[hardware]
telemetry_interval_ms = 1000

[llama]
enabled = false                         # optional llama.cpp backend, not LM Studio
rpc_port = 0
listen_port = 18080
draft_model = null
model_dir = null                        # required existing directory when enabled = true
```

---

## API Reference

See [`docs/API.md`](docs/API.md) for full request/response schemas.

| Endpoint | Method | Auth | Description |
|---|---|---|---|
| `/health` | `GET` | none | Node health, `node_id`, and local CPU/GPU thermals |
| `/v1/models` | `GET` | gateway key | Merged local + trusted peer model inventory |
| `/v1/chat/completions` | `POST` | gateway key | Routed chat completion (streaming SSE, tool harness, or orchestration) |
| `/v1/agent/completions` | `POST` | gateway key | Server-side sandboxed agent tool loop |
| `/v1/workspace/{name}` | `GET` | gateway key | Generated workspace PNG artifact (`qr-<hex>.png`) |
| `/v1/embeddings` | `POST` | gateway key | Proxied embeddings with connect-phase failover |
| `/orchestrator/status` | `GET` | gateway key | Active workflows, agents, consensus, GPU admission, circuit breakers |
| `/orchestrator/tasks` | `POST` / `GET` | gateway key | Submit or inspect multi-agent DAG workflows |
| `/api/nodes` | `GET` | admin key | Logical peers with `availability`, `active_endpoint`, `link_quality`, `endpoints`, GPUs, and models |
| `/api/nodes/add` | `POST` | admin key | Add a peer manually via `{"address": "host:port"}` (MagicDNS hostname or IP) |
| `/api/nodes/{id}` | `GET` / `DELETE` | admin key | Inspect or remove a peer and its persisted endpoints |
| `/api/nodes/{id}/trust` | `POST` | admin key | Set `{"trust": "trusted" \| "revoked"}` (plus optional `accept_move`) |
| `/api/nodes/{id}/connect` | `POST` | admin key | Trust (if needed) and probe peer immediately |
| `/api/nodes/{id}/disconnect` | `POST` | admin key | Suspend routing to peer without revoking trust |
| `/api/nodes/{id}/reconnect` | `POST` | admin key | Resume peer, verify pending move, and re-probe |
| `/api/nodes/{id}/endpoints` | `POST` | admin key | Verify and attach an additional multi-path endpoint to an existing peer |
| `/api/nodes/{id}/workloads` | `POST` | admin key | Toggle `{"accepting_workloads": true \| false}` |
| `/api/network/diagnostics` | `GET` | admin key | Local adapters, UDP/multicast/IPv6/mDNS/Tailscale diagnostics, ARP cache, and peer path summary |
| `/api/roles` / `/api/roles/{role}` | `POST` / `DELETE` | admin key | Persist `swarm/<role>` model assignments |
| `/api/scheduling` | `GET` / `POST` | admin key | Read or switch active scheduling profile |
| `/telemetry` | `WS` | first-frame `{"api_key":...}` | Real-time hardware + link-quality telemetry stream |
| `/api/node/identity` | `GET` | signed payload | Unauthenticated signed beacon for manual/mDNS/Tailscale verification |
| `/api/node/probe` | `POST` | rate-limited sink | 1 MiB bandwidth probe sink (`2 rps/IP`) |
| `/api/node/{trust,status,models,models/load,models/unload}` | `GET` / `POST` | Ed25519 node sig | Signed peer-to-peer trust, status, and VRAM lifecycle routes |

---

## Testing & Verification

```bash
# Run full Rust unit + integration test suite (254 tests)
cargo test --no-fail-fast

# Build release daemon
cargo build --release

# Build frontend bundle
cd frontend && npm run build
```

The automated test suite (`254` tests across unit suites, [daemon/tests/network_resilience.rs](daemon/tests/network_resilience.rs), [daemon/src/discovery/tailscale.rs](daemon/src/discovery/tailscale.rs), [daemon/src/node_pair_test.rs](daemon/src/node_pair_test.rs), and `daemon/tests/{qr,shutdown}.rs`) covers multi-node UDP/mDNS discovery, Tailscale `status --json` parsing and signed `/api/node/identity` probing, MagicDNS hostname parsing, peer-table scalability bounds, UDP port-conflict supervisor recovery, UDP timeouts with healthy TCP heartbeats, DHCP address transitions, simultaneous Wi-Fi + Ethernet endpoints, live primary-to-backup failover, data-plane connect-only failover without duplicate execution, link-quality scoring tiers & hysteresis, circuit-breaker tripping/recovery, IPv6 `[::1]` formatting & endpoints, and flood/oversize/invalid-signature security filtering.

---

## Directory Structure

```text
Temu_Borg/
├── Cargo.toml
├── Cargo.lock
├── .cargo/config.toml
├── AGENTS.md
├── README.md
├── launch.sh
├── assets/
│   ├── temu-borg.png
│   └── temu-borg.svg
├── daemon/
│   ├── Cargo.toml
│   ├── tests/
│   │   ├── network_resilience.rs   # Multi-path, failover, discovery & security suite
│   │   ├── qr.rs
│   │   └── shutdown.rs
│   └── src/
│       ├── lib.rs                  # Daemon wiring, supervisors & graceful shutdown
│       ├── main.rs                 # CLI (--config, --init-config, --data-dir)
│       ├── config.rs               # TOML config & startup validation
│       ├── identity.rs             # Ed25519 NodeId & TrustState
│       ├── auth/                   # Signed node request verification & nonce cache
│       ├── store.rs / schema.sql   # SQLite WAL persistence (nodes, peer_endpoints, kv)
│       ├── registry.rs             # Model inventory & role mapping
│       ├── hardware/               # sysinfo / hwmon / nvidia-smi adapters
│       ├── lms/                    # LM Studio CLI + REST adapters
│       ├── discovery/              # interfaces.rs, beacon.rs (broadcast/multicast/IPv6), mdns.rs, tailscale.rs
│       ├── link/                   # probe.rs, quality.rs, multipath.rs
│       ├── llama.rs                # Optional llama.cpp + RPC planner
│       ├── telemetry.rs            # Non-blocking WebSocket broadcast hub
│       ├── control/                # swarm.rs, scheduler.rs, vram_broker.rs, heartbeat_monitor.rs
│       ├── tools/                  # Sandboxed agent loop, harness, QR, filesystem/exec tools
│       ├── mcp/                    # Stdio & HTTP MCP client
│       ├── orchestrator/           # DAG planner, per-GPU admission, judges, circuit breakers
│       ├── ide/                    # Jailed workspace FS + PTY terminal WebSocket
│       └── data/                   # gateway.rs, routing.rs, streaming.rs, limit.rs, orchestrate.rs
├── frontend/                       # Vite + React + Tailwind operator console
├── services/
│   ├── install.sh                  # Linux (systemd user/system) & macOS (launchd) installer
│   ├── linux/
│   ├── macos/
│   └── windows/
└── docs/
    ├── API.md
    ├── ARCHITECTURE.md
    ├── CONFIG.md
    ├── INTEGRATION.md
    ├── LIMITATIONS.md
    ├── ORCHESTRATOR.md
    ├── PAIRING.md
    ├── SECURITY.md
    ├── TOOLS.md
    ├── TOOL_CALLING.md
    └── images/                     # Console screenshots & SVG architecture/discovery diagrams
```

---

## Known Limitations

- **Multi-Machine Physical LAN Testing**: Multi-node discovery, multicast, IPv6, DHCP transitions, and Wi-Fi/Ethernet failover have been verified via automated integration tests on a single Linux host; end-to-end physical multi-machine LAN validation across separate hardware NICs, switches/APs, and Windows/macOS hosts requires a physical multi-node testbed.
- **No Cross-Node Tensor Splitting for LM Studio**: LM Studio's REST API does not split a single inference pass across machines. Parallel requests scale across nodes; `.gguf` RPC offloading requires `llama.enabled = true`, local `llama-server`/`rpc-server` binaries, and trusted RPC peers.
- **Per-Card VRAM**: Two GPUs on one host are admitted independently and never summed into one pool. RAM spill uses LM Studio's `--gpu` ratio only when system RAM is measured and headroom exceeds `vram.ram_reserve_bytes`.
- **Sensor Availability**: CPU fan RPM requires an `hwmon` CPU fan label; NVIDIA fan speed is reported as a percentage. Unread sensors remain `null`.
- **Windows Builds**: Require MSVC linker + Windows SDK `.lib` files (or `lld-link` + SDK) and `winsw.exe` for the service wrapper.

---

## Roadmap

| Phase | Feature | Status |
|---|---|---|
| 1 | Daemon, LM Studio detection, Ed25519 identity, trust store, TOML config | Implemented |
| 2 | Multi-protocol LAN discovery (directed broadcast, IPv4/IPv6 multicast, mDNS, Tailscale, MagicDNS, manual, ARP diag) | Implemented |
| 3 | Continuous link-quality scoring, multi-path endpoints, hysteresis routing & connect failover | Implemented |
| 4 | OpenAI-compatible gateway, streaming SSE, VRAM broker, signed remote model lifecycle | Implemented |
| 5 | Multi-agent orchestrator, per-GPU admission, judge consensus, circuit breakers, sandboxed tools & MCP | Implemented |
| 6 | Operator UI + jailed IDE & PTY terminal console | Implemented |
| 7 | Optional llama.cpp `.gguf` + RPC peer offloading (requires configured local binaries) | Optional |

---

## License

MIT. See [`LICENSE`](LICENSE).
