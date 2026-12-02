# Temu Borg

**Temu Borg** is a LAN AI swarm orchestrator. Each machine running LM Studio also runs the `lm-swarm` daemon. Clients talk to one OpenAI-compatible gateway, and the daemon routes chat completions to a trusted node that has the model.

The console below is the running UI at `http://127.0.0.1:5173/` on this machine. The top bar shows gateway status, CPU temperature, and each GPU on its own: temperature, fan percent, utilization, and used VRAM against that card's total. The RAM pill is measured system memory (`sysinfo`), with the LM Studio offload mode beside it (`gpu ratio` when `lms load --gpu` accepts an offload ratio). That RAM figure is not extra VRAM, and the two cards are not added together. A filled mark in the model list is a model LM Studio already has loaded. Settings holds the gateway key and the admin key. Chat uses the gateway key. Nodes, roles, and scheduling use the admin key.

![Temu Borg console on a wide window, with per-GPU VRAM, measured RAM, run mode, and agent tools](docs/images/ui-desktop.png)

The same screen stacks when the window is narrow. Each GPU and the RAM line wrap onto their own row.

![Temu Borg console on a narrow window](docs/images/ui-narrow.png)

Run mode is `automatic`, `direct`, `swarm`, `consensus`, or `resource-saver`. Agent tools can be on in every mode. Direct calls `POST /v1/agent/completions`. The other modes call `POST /orchestrator/tasks`, and tool-capable roles use that same loop. A reply that names a workspace QR file is drawn in the chat, on a white square, from `GET /v1/workspace/qr-<hex>.png`.

![A QR request in the chat. The reply names the PNG, and the picture is shown under it.](docs/images/chat-qr.png)

```bash
curl http://localhost:8080/health
curl http://localhost:8080/v1/models
curl -N http://localhost:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"<model-id>","messages":[{"role":"user","content":"hello"}],"stream":true}'
```

Continue, Cline, Open WebUI, and the Python `openai` SDK work with `base_url="http://<swarm-ip>:8080/v1"`. When `auth.enabled` is true, send `auth.gateway_api_key` as the bearer token.

Linux is the tested install path. Windows needs the Windows SDK (or `lld-link` plus the SDK libraries) and a [WinSW](https://github.com/winsw/winsw/releases) binary named `winsw.exe` next to `services/windows/install-lm-swarm.ps1`. The script stops if either `winsw.exe` or `lm-swarm.exe` is missing. macOS uses the launchd plist installed by `services/install.sh`; the binary and config must already exist at the paths in that plist.

---

## What it does

Every machine runs `lm-swarm`. Each daemon:

1. **Detects** local LM Studio (`lms` on `PATH`, REST API on `127.0.0.1:1234`). A node with no `lms` still serves as a gateway for peers.
2. **Discovers** peers with a signed UDP beacon on `discovery.broadcast_port` (default `9101`, every 5s). The source address of the packet is the peer address. A discovered peer stays `unknown` until an operator marks it `trusted`.
3. **Samples** local CPU, RAM, CPU temperature, GPU temperature, and GPU fan speed on `hardware.telemetry_interval_ms` (default 1s), refreshes the local model list every 5s, and publishes those samples on WebSocket `/telemetry`. Peer VRAM on that stream comes from signed beacons. A beacon does not carry utilization, temperature, or fan speed. A sensor this machine does not expose stays absent.
4. **Schedules** `/v1/chat/completions` onto a trusted node that actually has the requested model. Scoring uses VRAM, load state, health, GPU and CPU samples, and manual priority.
5. **Brokers VRAM** on the node that will serve the request. Idle models can be unloaded. A model with in-flight requests is not unloaded.
6. **Serves** `http://<swarm-ip>:8080/v1` and proxies the completion, including SSE streams, to that node's LM Studio.
7. **Plans** a workflow when a task needs one. Automatic mode leaves a short chat on the streaming path. Swarm, consensus, and resource-saver modes use the orchestrator. Each GPU is scheduled on its own VRAM, temperature, and load. A model that is already loaded is admitted without reserving its weights a second time. See `docs/ORCHESTRATOR.md`.
8. **Runs tools** on this machine when agent tools are on. Direct mode and orchestrated roles that are allowed to call tools share `daemon/src/tools/agent.rs`. Judges read the tool results and do not call tools. A task that requires a file or a QR code is not complete on a prose claim. See `docs/TOOLS.md`.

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

The control plane (discovery, trust, scheduling, VRAM decisions, SQLite) does not run inference. The data plane forwards a normal chat body to LM Studio and relays the response, including fields the gateway does not interpret (`tools`, images, `response_format`). A request with `"agent": true`, or `POST /v1/agent/completions`, runs the local tool loop instead. Orchestrated roles that run tools call that same loop. See `docs/TOOLS.md`.

---

## Frontend

The Vite + React UI (`frontend/`, dev server on `:5173`) proxies `/v1`, `/api`, `/health`, `/orchestrator`, and `/telemetry` to `127.0.0.1:8080`. The top bar shows gateway status, this machine's CPU temperature and fan, each GPU's temperature, fan, utilization, and VRAM, measured free RAM against total RAM, and a Settings button. CPU temperature is `k10temp` Tctl or `coretemp` Package id 0. CPU fan speed is RPM only when a hwmon label names the CPU fan. GPU fan speed is the percent `nvidia-smi` reports, not RPM. A missing sensor is left blank. RAM comes from `sysinfo` available memory. The label next to it is `gpu ratio` when LM Studio's `lms load --gpu` is an offload ratio, and it is omitted when that flag was not found. Settings holds the endpoint, the node id, the gateway key, and the admin key.

The page shows the model list, a run-mode select, an agent-tools switch, and the chat. Direct mode with tools calls `POST /v1/agent/completions` and shows each tool request, its status, and its result. Automatic, swarm, consensus, and resource-saver call `POST /orchestrator/tasks` and list each role's state. With tools on, those roles that are allowed to call tools use the same loop, and the stage list shows each call. A chat message that contains `qr-<hex>.png` loads that file from `GET /v1/workspace/<name>` and draws it on white. The backend select (swarm, Ollama, or a configured OpenAI-compatible server) and the protocol select (auto, native, or assisted) are on the Direct path. Node trust and revoke, a pending address move, VRAM and link class, role assignment, and the six scheduling profiles stay on the side. VRAM conservation stays on screen next to the hardware weights of the profile the next chat uses. Choosing a profile saves it, and the next start keeps that choice ahead of `scheduling.profile`. `launch.sh` starts the user service if it is down, starts the dev server if port 5173 is closed, and opens the console.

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
# status, service, endpoint, node_id, and thermal
# thermal.cpu_temperature_c, thermal.cpu_fan_rpm, thermal.gpus[].temperature_c, thermal.gpus[].fan_speed_percent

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

`lm-swarm --init-config` writes this shape. Keys from older notes that this daemon does not read: `listen_addr`, `require_pairing`, `reserve_bytes`, `bind_interface`, and a `[telemetry]` table. `manual_peers` lives under `[discovery]`, not `[node]`.

```toml
[node]
name = "lm-swarm-node"
data_dir = null                    # default: the user data dir / lm-swarm
                                   # CLI --data-dir overrides this
inference_port = 1234              # local LM Studio port advertised to peers

[gateway]
bind_addr = "127.0.0.1:8080"      # loopback until you choose a LAN address
request_timeout_secs = 300
max_request_body_bytes = 16777216  # 16 MiB
rate_limit_rps = 0                 # 0 disables the /v1 per-IP limiter
tls_cert = null                    # both empty: plaintext
tls_key = null                     # both set to readable PEM files: HTTPS
allow_plaintext_lan = false       # set true to bind a LAN address without TLS

[discovery]
enabled = true
broadcast_port = 9101
broadcast_interval_secs = 5
peer_timeout_secs = 30
probe_timeout_ms = 3000
mdns = false
manual_peers = []                  # ["10.0.0.5:8080"] peer gateway ip:port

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
ram_reserve_bytes = 0              # 0 means 2 GiB left for the OS

[auth]
enabled = true
gateway_api_key = "<generated>"
admin_api_key = "<generated>"
trusted_nodes = []                 # node ids treated as already trusted

[hardware]
telemetry_interval_ms = 1000

[llama]
enabled = false                    # optional llama.cpp backend, not LM Studio
rpc_port = 0
listen_port = 18080
draft_model = null
model_dir = null                   # required existing directory when llama.enabled is true
```

`--init-config` generates the two API keys, turns auth on, binds the gateway to loopback, and writes the file mode `0600`. `inference_port` is the local LM Studio port advertised to peers. A missing `[tools]` or `[orchestrator]` table keeps the defaults in `docs/CONFIG.md`. `vram.ram_reserve_bytes` of 0 means 2 GiB of system RAM is left for the OS.

Startup validation rejects an empty node name, a zero safety margin, a zero peer timeout, a zero broadcast interval while discovery is on, a zero telemetry interval, a zero request timeout, a zero probe timeout, a manual peer that is not `ip:port`, TLS config with only one path or a missing file, a non-loopback bind without TLS unless `gateway.allow_plaintext_lan` is true, `auth.enabled` with an empty gateway or admin key, and `llama.enabled` without an existing `llama.model_dir`. The gateway key and the admin key are separate: `/v1` and `/telemetry` take the gateway key, and `/api/nodes`, `/api/roles`, and `/api/scheduling` take the admin key.

---

## API

| Endpoint | Method | Auth | Description |
|---|---|---|---|
| `/health` | GET | none | `{ status, service, endpoint, node_id, thermal }`. `thermal` is this node's CPU temperature, CPU fan RPM, and each GPU's temperature and fan percent. Missing sensors are null |
| `/v1/models` | GET | gateway key when auth is on | Models in the registry. Each entry has `id`, `loaded`, `node`, `local` |
| `/v1/chat/completions` | POST | gateway key when auth is on | Routed chat completion. `stream: true` returns SSE. `"agent": true` runs the local tool loop |
| `/v1/agent/completions` | POST | gateway key when auth is on | The interactive tool loop. SSE events include tool requests, results, and text |
| `/v1/workspace/{name}` | GET | gateway key when auth is on | A workspace QR image. The name must be `qr-<hex>.png`. Anything else is 404 |
| `/v1/embeddings` | POST | gateway key when auth is on | Proxied embeddings. The daemon does not invent vectors |
| `/orchestrator/status` | GET | gateway key when auth is on | Workflow counts and measured RAM. `memory.source` is `sysinfo` or `unmeasured` |
| `/orchestrator/tasks` | POST | gateway key when auth is on | Start a workflow. `tools: true` lets tool-capable roles call the agent loop |
| `/orchestrator/tasks/{id}` | GET | gateway key when auth is on | Workflow state, node tool evidence, and `final_text` |
| `/api/nodes` | GET | admin key when auth is on | Known nodes, including VRAM and link class when measured |
| `/api/nodes/{node_id}/trust` | POST | admin key when auth is on | Body `{ "trust": "trusted" }` or `"revoked"` |
| `/api/roles` | POST | admin key when auth is on | Body `{ "role": "coder", "model": "<model id>" }` |
| `/api/roles/{role}` | DELETE | admin key when auth is on | Clears that role |
| `/api/scheduling` | GET | admin key when auth is on | `{ active, profiles }`. Each profile has `id`, `label`, `summary`, and hardware weights |
| `/api/scheduling` | POST | admin key when auth is on | Body `{ "profile": "vram-conservation" }`. Unknown names are 400. The choice is stored and used on the next start |
| `/telemetry` | WS | first text frame `{"api_key":"<gateway key>"}` when auth is on | `{ node_id, timestamp, hardware, link?, inference? }` |
| `/api/node/identity` | GET | signed beacon, no key | Beacon manual peers and mDNS verify |
| `/api/node/trust` | GET | signed node request | Whether this node trusts the caller |
| `/api/node/status` | GET | signed node request | Loaded models and VRAM on this node |
| `/api/node/models` | GET | signed node request | Model ids and sizes from local `lms` |
| `/api/node/models/load` | POST | signed node request | Load a model, evicting only idle residents |
| `/api/node/models/unload` | POST | signed node request | Unload a model that is not serving |

With auth enabled, `/v1` and `/telemetry` accept the gateway key. `/api/nodes`, `/api/roles`, and `/api/scheduling` accept only the admin key. `/health` stays open.

`model` may be a model id, or `swarm/<role>` after `POST /api/roles` tags a model with that role. A `.gguf` path is served by llama.cpp only when `llama.enabled` is true, the file is inside `llama.model_dir`, and `llama-server` is installed. Otherwise the request stays on LM Studio. A second model restarts `llama-server` instead of reusing the first process.

There is no patch-bay UI. A normal chat completion forwards a client `tools` array to LM Studio and does not run those calls. The daemon runs tools only on the agent path (`"agent": true`, `POST /v1/agent/completions`, or an orchestrated role with tools enabled). It does not advertise a tool-calling or vision capability flag.

---

## Scheduling and VRAM

The scheduler scores: model already loaded, free VRAM, whether the model fits, queue depth, GPU utilization, historical tokens/sec, health, measured latency, bandwidth, CPU, temperature, and manual priority. A node at `concurrency_limit_per_node` is left out. Latency is left out of the score until a probe has measured it. The console shows every profile. VRAM conservation is always listed beside the hardware weights of the active profile. `POST /api/scheduling` switches the live profile and stores it, so a restart keeps that choice ahead of the `scheduling.profile` default.

| Profile | Bias |
|---|---|
| `performance-first` | Throughput, then free VRAM and GPU use |
| `lowest-latency` | Measured link latency, and a model that is already loaded |
| `balanced` | Throughput, latency, health, and the hardware samples |
| `vram-conservation` | Free VRAM and a model that fits, ahead of speed |
| `model-affinity` | Keep a model on the node that already has it loaded |
| `manual` | Operator priorities in `manual_priorities` |

Queue depth is the number of in-flight requests the VRAM broker is tracking on that node. Peer latency and bandwidth come from the link probe after the first successful measurement. Local hardware samples and health are filled in by the sampler. A trusted or paired peer keeps the address stored when it was approved. A beacon from a new address waits until the operator accepts it.

Before a request is proxied, the target node's broker estimates model size, keeps `vram.safety_margin_bytes` free, and may `lms unload` an idle model before `lms load`. A model with active requests is left loaded. A model LM Studio already has loaded is admitted on that card without reserving its weights again. If an unloaded model cannot fit on the freest single card, and system RAM was measured, and the overflow fits above `vram.ram_reserve_bytes`, the broker loads it with `lms load --gpu` set to an offload ratio. That ratio is not a device index. The daemon does not choose which layers stay on the GPU, and it does not add the two cards into one pool. Unknown RAM does not authorize a spill. If the model cannot fit and RAM cannot hold the overflow, the request is refused.

---

## Discovery and trust

- UDP broadcast on `discovery.broadcast_port`. Set `discovery.enabled = false` to run without beacons.
- `discovery.manual_peers` lists `ip:port` gateway addresses for peers UDP cannot reach (Tailscale, other subnets). The port is the peer's gateway port, default 8080, not 9100. Listing an address does not trust it. A peer that is down logs a warning and does not stop the daemon.
- `discovery.mdns = true` also browses `_lm-swarm._tcp`. A service with no observed address is skipped.
- Each beacon carries the public key, display name, gateway port, model ids, and a VRAM summary. Peers ignore any address inside the payload and use the address they actually observed.
- Trust values that routing accepts are `trusted` and `paired`. New peers are stored as `unknown`. `revoked` peers are dropped and their later beacons are ignored.
- Approve a peer with `POST /api/nodes/<id>/trust` or the frontend. `auth.trusted_nodes` lists node ids that count as trusted without that call.
- `paired` is set only after this node trusts the peer and the peer's signed `/api/node/trust` says it trusts us. If the peer stops, the state returns to `trusted`. Discovery never creates `paired`.
- The link probe runs when a peer is first seen and when its address changes. Later beacons from the same address keep the measurement.

---

## Security

- Gateway key and admin key (`auth.enabled`). A new config turns auth on and refuses to start if either key is empty. The gateway key opens `/v1` and `/telemetry`. The admin key opens `/api/nodes`, `/api/roles`, and `/api/scheduling`.
- Operator routes and the inference routes are separate. Node lifecycle routes require a signed request from a trusted peer, not either API key.
- Request bodies are capped by `gateway.max_request_body_bytes`. `/api/node/probe` is capped at 1 MiB and 2 requests per second per address.
- `gateway.rate_limit_rps` limits `/v1` per client IP. `0` leaves that limiter off. Over the limit returns 429, before any LM Studio call. `/health` is not limited.
- `gateway.tls_cert` and `gateway.tls_key` together serve HTTPS. Either one alone, or a missing file, refuses to start. A non-loopback bind without TLS also refuses to start unless `gateway.allow_plaintext_lan` is true.
- The daemon does not expose a shell, and it does not phone home.

---

## Not in this build

- Splitting one LM Studio request across nodes or across the two GPUs. llama.cpp RPC can offload a `.gguf` only when that backend is enabled, the binaries exist, and the peer is trusted. LM Studio's own API does not do this. Parallel requests are separate completions, not one completion made faster.
- Treating system RAM as VRAM. A spill uses LM Studio's offload ratio only when RAM was measured and the overflow fits above the reserve.
- Speculative decoding until a draft file exists and a measured tokens/sec benefit is positive. No measurement is invented.
- Tool-calling and vision capability flags. Those fields are forwarded on a normal chat completion, not advertised. The agent loop is a separate path.
- A patch-bay or command-drawer UI.

---

## Known limitations

- `lms load` flags are probed against the installed LM Studio. Unsupported flags fall back, and the error from `lms` is returned as-is. `--gpu` is an offload ratio (`off`, `max`, or `0` to `1`) when the installed help text says so. It is not a device index.
- The orchestrator admits each job on one GPU. A loaded model is not charged for its weights again. Two cards are never summed. A spill into system RAM happens only when RAM was measured and the overflow fits above `vram.ram_reserve_bytes`.
- CPU fan RPM is reported only when a hwmon label names the CPU fan. NVIDIA fan speed is a percent of the card's intended speed, not RPM. AMD and Intel temperature and utilization depend on vendor tools. Missing readings stay unset.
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
│       ├── discovery/          # UDP beacon, optional mDNS
│       ├── link/               # gateway link probe
│       ├── llama.rs            # optional llama.cpp planner
│       ├── telemetry.rs        # WebSocket fan-out
│       ├── control/            # swarm, scheduler, VRAM broker
│       ├── tools/              # agent loop, sandbox, QR, MCP calls
│       ├── mcp/
│       ├── orchestrator/       # plan, per-GPU admission, judges
│       └── data/               # gateway, router, streaming proxy, rate limit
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
    ├── ORCHESTRATOR.md
    ├── TOOLS.md
    ├── PAIRING.md
    ├── SECURITY.md
    └── images/
```

`docs/` matches this daemon. `lm-swarm.toml` on a running machine is gitignored because it can hold API keys.

---

## Roadmap

| Phase | Feature | Status |
|---|---|---|
| 1 | Daemon, LM Studio detection, signed UDP discovery, optional mDNS, manual peers, trust, config | In this build |
| 2 | OpenAI chat and embeddings gateway, routing, streaming, role assignment | In this build |
| 3 | VRAM broker, safe unload/load, signed remote lifecycle, link probe | In this build |
| 4 | llama.cpp speculative decoding and RPC offload | Optional, and only with real binaries and a real measurement. Not LM Studio native |
| 5 | Operator UI | Chat, models, trust, per-GPU VRAM, measured RAM, link class, roles, scheduling profiles, CPU and GPU temperature and fan speed, run modes, agent tools, QR images in the chat |
| 6 | Orchestrator and tools | Workflows behind the existing gateway. Direct and tool-capable roles share one tool loop. A required QR or file is complete only after a verified tool result |

---

## License

MIT. See `LICENSE`.
