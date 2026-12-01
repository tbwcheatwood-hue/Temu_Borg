# Temu Borg

**Temu Borg** is a LAN AI swarm orchestrator. Each machine running LM Studio also runs the `lm-swarm` daemon. Clients talk to one OpenAI-compatible gateway, and the daemon routes chat completions to a trusted node that has the model.

```bash
curl http://localhost:8080/health
curl http://localhost:8080/v1/models
curl -N http://localhost:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"<model-id>","messages":[{"role":"user","content":"hello"}],"stream":true}'
```

Continue, Cline, Open WebUI, and the Python `openai` SDK work with `base_url="http://<swarm-ip>:8080/v1"`. When `auth.enabled` is true, send `auth.gateway_api_key` as the bearer token.

Linux is the tested install path. Windows needs the Windows SDK (or `lld-link` plus the SDK libraries) and a WinSW binary next to `services/windows/install-lm-swarm.ps1`. macOS uses the launchd plist installed by `services/install.sh`.

---

## What it does

Every machine runs `lm-swarm`. Each daemon:

1. **Detects** local LM Studio (`lms` on `PATH`, REST API on `127.0.0.1:1234`). A node with no `lms` still serves as a gateway for peers.
2. **Discovers** peers with a signed UDP beacon on `discovery.broadcast_port` (default `9101`, every 5s). The source address of the packet is the peer address. A discovered peer stays `unknown` until an operator marks it `trusted`.
3. **Samples** local CPU, RAM, and GPU on `hardware.telemetry_interval_ms` (default 1s) and refreshes the local model list every 5s.
4. **Schedules** `/v1/chat/completions` onto a trusted node that actually has the requested model. Scoring uses VRAM, load state, health, GPU and CPU samples, and manual priority.
5. **Brokers VRAM** on the node that will serve the request. Idle models can be unloaded. A model with in-flight requests is not unloaded.
6. **Serves** `http://<swarm-ip>:8080/v1` and proxies the completion, including SSE streams, to that node's LM Studio.

Beacons are signed with the node's Ed25519 key. The node id is SHA-256 of the public key. Node-to-node load and unload calls are signed too. Discovery does not grant trust.

---

## Architecture

```mermaid
flowchart TB
    subgraph Client["Clients"]
        C1[Chat completions]
        C2[Models list]
    end

    subgraph Gateway["Gateway :8080"]
        G1["/v1 chat + models"]
        G2[Router]
        G3["/api/nodes trust"]
    end

    subgraph NodeA["This node"]
        A1[lms load / unload]
        A2["LM Studio :1234/v1"]
        A3[Hardware sample]
    end

    subgraph NodeB["Trusted peer"]
        B1[lms load / unload]
        B2["LM Studio :1234/v1"]
    end

    subgraph Swarm["UDP beacon :9101"]
        S1[Signed identity]
        S2[Trust store]
        S3[Scheduler]
    end

    C1 --> Gateway
    C2 --> Gateway
    Gateway --> G2
    G2 -->|local| NodeA
    G2 -->|signed node API| NodeB
    NodeA -.->|beacon| Swarm
    NodeB -.->|beacon| Swarm
```

The control plane (discovery, trust, scheduling, VRAM decisions, SQLite) does not run inference. The data plane forwards the chat body to LM Studio and relays the response, including fields the gateway does not interpret (`tools`, images, `response_format`).

---

## Frontend

The Vite + React UI (`frontend/`, dev server on `:5173`) proxies `/v1`, `/api`, and `/health` to `127.0.0.1:8080`. It shows gateway health, the model list, a streaming chat box, and a node list with trust and revoke. Loading nodes uses the admin key when auth is on.

---

## Quick start

### Build

```bash
cargo build --release
```

### Config

```bash
./target/release/lm-swarm --init-config lm-swarm.toml
./target/release/lm-swarm --config lm-swarm.toml
```

The process refuses to start when the config file is missing. `lm-swarm.toml` holds API keys when you set them, and it is gitignored.

### Check

```bash
curl http://localhost:8080/health
# {"endpoint":"/v1","node_id":"<64 hex chars>","service":"lm-swarm-gateway","status":"ok"}

curl http://localhost:8080/v1/models
# {"data":[...],"object":"list"}
```

### Frontend

```bash
cd frontend
npm install
npm run dev      # :5173, proxies to :8080
npm run build
```

### Linux service

From the repo root, after `cargo build --release`:

```bash
# current user, so the daemon can see that user's lms
services/install.sh --user --config lm-swarm.toml

# system unit as user lm-swarm, binary in /opt/lm-swarm (needs sudo)
services/install.sh
```

`--user` is the right choice when LM Studio is installed for a desktop user. The system unit only finds `lms` if it is on the system `PATH` (for example `/usr/local/bin`).

---

## Configuration

`lm-swarm --init-config` writes this shape. Unknown keys in older docs (`listen_addr`, `manual_peers`, `require_pairing`, `reserve_bytes`, a `[telemetry]` table) are not read.

```toml
[node]
name = "lm-swarm-node"
data_dir = null                    # default: the user data dir / lm-swarm
                                   # CLI --data-dir overrides this

[gateway]
bind_addr = "0.0.0.0:8080"
request_timeout_secs = 300
max_request_body_bytes = 16777216  # 16 MiB

[discovery]
enabled = true
broadcast_port = 9101
broadcast_interval_secs = 5
peer_timeout_secs = 30

[scheduling]
profile = "balanced"               # performance-first | lowest-latency | balanced
                                   # vram-conservation | model-affinity | manual
concurrency_limit_per_node = 4
excluded_nodes = []
manual_priorities = []             # [{ node_id = "<64 hex>", priority = 5 }]

[vram]
safety_margin_bytes = 2147483648   # 2 GiB
load_timeout_secs = 300
unload_timeout_secs = 120

[auth]
enabled = false
gateway_api_key = null
admin_api_key = null
trusted_nodes = []                 # node ids treated as already trusted

[hardware]
telemetry_interval_ms = 1000
```

Startup validation rejects an empty node name, a zero safety margin, a zero peer timeout, a zero broadcast interval while discovery is on, a zero telemetry interval, a zero request timeout, and `auth.enabled` with an empty gateway key.

---

## API

| Endpoint | Method | Auth | Description |
|---|---|---|---|
| `/health` | GET | none | `{ status, service, endpoint, node_id }` |
| `/v1/models` | GET | gateway key when auth is on | Models in the registry. Each entry has `id`, `loaded`, `node`, `local` |
| `/v1/chat/completions` | POST | gateway key when auth is on | Routed chat completion. `stream: true` returns SSE |
| `/api/nodes` | GET | admin key when auth is on | Known nodes: id, name, address, port, trust, online, healthy |
| `/api/nodes/{node_id}/trust` | POST | admin key when auth is on | Body `{ "trust": "trusted" }` or `"revoked"` |
| `/api/node/status` | GET | signed node request | Loaded models and VRAM on this node |
| `/api/node/models` | GET | signed node request | Model ids and sizes from local `lms` |
| `/api/node/models/load` | POST | signed node request | Load a model, evicting only idle residents |
| `/api/node/models/unload` | POST | signed node request | Unload a model that is not serving |

With auth enabled, `/v1` accepts the gateway key or the admin key. `/api/nodes` accepts only the admin key. `/health` stays open.

`model` may be a model id, or `swarm/<role>` when the registry already has a model tagged with that role. This build has no HTTP route to assign roles. A `swarm/coder` request returns 404 until something has tagged a model with `coder`.

There is no `/v1/embeddings` route and no `/telemetry` WebSocket.

---

## Scheduling and VRAM

The scheduler scores: model already loaded, free VRAM, whether the model fits, queue depth, GPU utilization, historical tokens/sec, health, latency, bandwidth, CPU, temperature, and manual priority.

| Profile | Bias |
|---|---|
| `performance-first` | Throughput |
| `lowest-latency` | Latency |
| `balanced` | Throughput, latency, and health |
| `vram-conservation` | Prefer a model that is already loaded |
| `model-affinity` | Keep a model on the node that has it |
| `manual` | Operator priorities in `manual_priorities` |

In this build, queue depth is always reported as 0, and peer latency and bandwidth stay empty because the link prober is not called. Local hardware samples and health are filled in.

Before a request is proxied, the target node's broker estimates model size, keeps `vram.safety_margin_bytes` free, and may `lms unload` an idle model before `lms load`. A model with active requests is left loaded. If the model cannot fit, the request is refused.

---

## Discovery and trust

- UDP broadcast on `discovery.broadcast_port`. Set `discovery.enabled = false` to run a single node with no beacons.
- Each beacon carries the public key, display name, gateway port, model ids, and a VRAM summary. Peers ignore the address inside the payload and use the packet source.
- Trust values that routing accepts are `trusted` and `paired`. New peers are stored as `unknown`. `revoked` peers are dropped and their later beacons are ignored.
- Approve a peer with `POST /api/nodes/<id>/trust` or the frontend. `auth.trusted_nodes` lists node ids that count as trusted without that call.
- Nothing in this build sets `paired`. mDNS is a stub and returns no peers. There is no `manual_peers` list for Tailscale or other subnets.

---

## Security

- Optional gateway key and admin key (`auth.enabled`). Auth refuses to start without a gateway key.
- Operator routes and the inference routes are separate. Node lifecycle routes require a signed request from a trusted peer, not the gateway key.
- Request bodies are capped by `gateway.max_request_body_bytes`.
- The daemon does not expose a shell, and it does not phone home.
- TLS and request rate limiting are not implemented. Bind `gateway.bind_addr` to a LAN address if the host is reachable beyond the subnet you trust.

---

## Not in this build

- WebSocket telemetry and the patch-bay / command-drawer UI.
- Calling the link prober, so link class never changes scheduling.
- mDNS, and static peers off the broadcast subnet.
- TLS, rate limiting, and mutual `paired` trust.
- `POST /v1/embeddings`, and an API to assign `swarm/<role>` tags.
- Speculative decoding and splitting one request across nodes. Several machines run independent requests in parallel. That is not one request spread across GPUs.

---

## Known limitations

- `lms load` flags are probed against the installed LM Studio. Unsupported flags fall back, and the error from `lms` is returned as-is.
- AMD and Intel temperature and utilization depend on vendor tools. Missing tools stay `None`.
- Apple Silicon memory is one pool. The scheduler treats unified and discrete VRAM differently when the probe reports which it is.
- A Windows build needs the Windows SDK `.lib` files, or `lld-link` from the Rust toolchain plus those libraries. See `.cargo/config.toml`.

---

## Directory structure

```
Temu_Borg/
├── Cargo.toml
├── Cargo.lock
├── .cargo/config.toml
├── AGENTS.md
├── README.md
├── daemon/
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs              # assembly and shutdown
│       ├── main.rs             # --config, --init-config, --data-dir
│       ├── config.rs
│       ├── identity.rs         # Ed25519 node id and trust
│       ├── auth/               # signed node requests
│       ├── store.rs
│       ├── schema.sql
│       ├── registry.rs
│       ├── hardware/
│       ├── lms/
│       ├── discovery/          # UDP beacon; mDNS stub
│       ├── link/               # prober, not called from the daemon loop
│       ├── control/            # swarm, scheduler, VRAM broker
│       └── data/               # gateway, router, streaming proxy
├── frontend/
├── services/
│   ├── install.sh
│   ├── linux/lm-swarm.service
│   ├── linux/lm-swarm.user.service
│   ├── windows/install-lm-swarm.ps1
│   └── macos/io.lmswarm.node.plist
└── docs/
    ├── ARCHITECTURE.md
    ├── API.md
    ├── CONFIG.md
    ├── LIMITATIONS.md
    ├── PAIRING.md
    └── SECURITY.md
```

`docs/ARCHITECTURE.md`, `docs/API.md`, `docs/CONFIG.md`, `docs/PAIRING.md`, and `docs/SECURITY.md` still describe routes and config keys this daemon does not implement. This README matches the code.

---

## Roadmap

| Phase | Feature | Status |
|---|---|---|
| 1 | Daemon, LM Studio detection, signed UDP discovery, trust, config | In this build. Live WebSocket telemetry is not. |
| 2 | OpenAI chat gateway, routing, streaming | In this build. Role aliases resolve only after a model is tagged. |
| 3 | VRAM broker, safe unload/load, signed remote lifecycle | In this build |
| 4 | Speculative decoding, pipeline or tensor split | Not started |
| 5 | Operator UI | Chat, model list, and trust/revoke. Patch-bay and command drawer are not in this build. |

---

## License

MIT. The repo does not include a `LICENSE` file yet.
