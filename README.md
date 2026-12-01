# Temu Borg

**Temu Borg** — a lightweight, cross-platform LAN AI swarm orchestrator that turns every machine running LM Studio into a coordinated inference node behind a single OpenAI-compatible endpoint.

Expose `http://<swarm-ip>:8080/v1` and route chat completions across your LAN with model-affinity scheduling, VRAM-aware load/unload, heartbeat-based health, and a real-time patch-bay topology UI.

```bash
curl http://localhost:8080/v1/models
curl -N http://localhost:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"swarm/coder","messages":[{"role":"user","content":"hello"}],"stream":true}'
```

Works with Continue, Cline, Open WebUI, or the Python `openai` SDK with `base_url="http://<swarm-ip>:8080/v1"`.

---

## What it does

Every machine runs the `lm-swarm` daemon. Each daemon:

1. **Detects** local LM Studio (CLI `lms` + local REST API on `127.0.0.1:1234`).
2. **Discovers** peers over the LAN via UDP broadcast beacons (5s interval).
3. **Reports** hardware (CPU/RAM/GPU) and model inventory every second over WebSocket telemetry.
4. **Schedules** incoming requests across nodes using weighted scoring (VRAM, load, latency, model-affinity, health).
5. **Broker VRAM** — unloads idle models and loads requested ones, never unloading a model actively serving requests.
6. **Serves** one unified OpenAI-compatible gateway endpoint (`:8080/v1`) that aggregates all nodes.

---

## Architecture

```mermaid
flowchart TB
    subgraph Client["Client apps (Continue / Cline / Open WebUI / SDK)"]
        C1[Chat completions]
        C2[Models list]
    end

    subgraph Gateway["OpenAI Gateway  :8080/v1"]
        G1[REST API + SSE streaming]
        G2[Smart router]
        G3[Role aliases swarm/*]
    end

    subgraph NodeA["Node A  192.168.1.10:9100"]
        A1[lms CLI load/unload]
        A2[LM Studio REST :1234/v1]
        A3[Hardware probe]
        A4[Telemetry WS]
    end

    subgraph NodeB["Node B  192.168.1.11:9100"]
        B1[lms CLI load/unload]
        B2[LM Studio REST :1234/v1]
        B3[Hardware probe]
        B4[Telemetry WS]
    end

    subgraph Swarm["LAN discovery (UDP beacon :9101)"]
        S1[Heartbeats + trust]
        S2[VRAM broker]
        S3[Scheduler]
    end

    C1 --> Gateway
    C2 --> Gateway
    Gateway --> G2
    G2 -->|route| NodeA
    G2 -->|route| NodeB
    NodeA -.->|beacon| Swarm
    NodeB -.->|beacon| Swarm
    Swarm --> Gateway
    A4 -.->|WS :8080/telemetry| Gateway
    B4 -.->|WS :8080/telemetry| Gateway
```

### Control plane vs data plane

```mermaid
graph LR
    subgraph CP["Control plane (never blocks inference)"]
        D[Discovery / beacons]
        R[Registration + trust]
        H[Heartbeats + health]
        T[Telemetry 1s WS stream]
        Sc[Scheduler + scoring]
        V[VRAM broker]
        P[SQLite persistence]
    end

    subgraph DP["Data plane (inference path)"]
        GW[OpenAI gateway :8080/v1]
        RT[Router: affinity + load-balance]
        SS[SSE streaming proxy]
    end

    CP -.->|config, routing hints| DP
    DP -.->|results, metrics| CP
```

---

## Screenshots / topology UI

The frontend (Vite + React + Tailwind) renders a dot-grid **patch-bay topology** with animated cables between nodes, a telemetry console, and a command drawer for load/unload/prewarm.

```mermaid
flowchart LR
    subgraph UI["Frontend  :5173 (dev) / static build"]
        P1[Patch-bay topology]
        P2[Animated node cables]
        P3[Telemetry console]
        P4[Command drawer]
    end

    UI -->|WS /telemetry| D1[Daemon :8080]
    UI -->|HTTP /v1| D1
```

---

## Quick start

### 1. Build the daemon

```bash
# Requires MSVC toolchain + Windows SDK on Windows, or a C compiler on Linux/macOS
cargo build --release
```

Windows without Visual Studio: see `.cargo/config.toml` — it uses `lld-link.exe` from the Rust toolchain with Windows SDK `.lib` paths. You still need the Windows SDK libraries present.

### 2. Generate config

```bash
./target/release/lm-swarm --init-config lm-swarm.toml
```

Edit `lm-swarm.toml` (node name, gateway port, scheduling profile, auth).

### 3. Run

```bash
./target/release/lm-swarm --config lm-swarm.toml
```

The gateway listens on `0.0.0.0:8080`. Verify:

```bash
curl http://localhost:8080/health
# {"endpoint":"/v1","service":"lm-swarm-gateway","status":"ok"}

curl http://localhost:8080/v1/models
# {"data":[],"object":"list"}
```

### 4. Run the frontend

```bash
cd frontend
npm install
npm run dev      # Vite on :5173, proxies to :8080
npm run build    # static production build
```

---

## Configuration (`lm-swarm.toml`)

```toml
[node]
name = "lm-swarm-node"
listen_addr = "0.0.0.0:9100"
manual_peers = []              # ["10.0.0.5:9100", "tailscale-ip:9100"]

[gateway]
bind_addr = "0.0.0.0:8080"
openai_prefix = "/v1"
request_timeout_secs = 300
max_request_body_bytes = 16777216

[discovery]
enabled = true
broadcast_port = 9101
broadcast_interval_secs = 5
peer_timeout_secs = 30
probe_timeout_ms = 5000

[scheduling]
profile = "balanced"           # performance-first | lowest-latency | balanced | vram-conservation | model-affinity | manual
concurrency_limit_per_node = 4
excluded_nodes = []

[vram]
safety_margin_bytes = 2147483648   # 2 GiB
reserve_bytes = 1073741824         # 1 GiB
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

[telemetry]
enabled = true
interval_ms = 1000
ws_path = "/telemetry"
```

Configuration is validated at startup; invalid values abort. Values persist in SQLite and survive restarts.

---

## API reference

Base: `http://<swarm-ip>:8080/v1`

| Endpoint | Method | Description |
|---|---|---|
| `/health` | GET | Gateway health `{ status, service, endpoint }` |
| `/v1/models` | GET | List models known to the swarm |
| `/v1/chat/completions` | POST | Chat completion (streaming + non-streaming) |
| `/telemetry` | WS | Real-time hardware + inference samples (1s) |

Python OpenAI SDK:

```python
from openai import OpenAI
client = OpenAI(base_url="http://<swarm-ip>:8080/v1", api_key="optional-key")
r = client.chat.completions.create(
    model="swarm/coder",
    messages=[{"role": "user", "content": "hello"}],
    stream=True,
)
```

Role aliases (`swarm/coder`, `swarm/architect`, …) work as model names and are resolved through the registry + scheduler.

---

## Scheduling & VRAM broker

The scheduler scores nodes on: model loaded, available VRAM, model fit, queue depth, GPU utilization, tokens/sec, health, latency, throughput, CPU, temperature, and manual priority. Six profiles:

| Profile | Bias |
|---|---|
| `performance-first` | Max tokens/sec, raw throughput |
| `lowest-latency` | Min TTFT + link quality |
| `balanced` | Mix of throughput + latency + health |
| `vram-conservation` | Avoid swaps, prefer loaded models |
| `model-affinity` | Keep model on same node |
| `manual` | Admin-set node priorities |

VRAM broker: before routing Model B to a node holding Model A, it estimates Model B memory (weights + KV + context + overhead), checks the safety margin, and if Model A is idle (no active requests) runs `lms unload` then `lms load <model> --gpu max`. Never unloads a model actively serving requests without admin override.

---

## Discovery & links

- UDP broadcast beacon on a dedicated port; automatic subnet discovery.
- Optional manual peers for VLANs / Tailscale / remote subnets.
- Duplicate-node detection by Ed25519 NodeId.
- 2s micro-ping/bandwidth probe at handshake classifies links: **10GbE / 2.5GbE / 1GbE / Wi-Fi / Other**. Slow links are reserved for standalone parallel requests, draft models, embeddings, lightweight agent workloads — never for tensor/layer splitting.

```mermaid
sequenceDiagram
    participant NA as Node A
    participant NB as Node B
    participant GW as Gateway
    NA->>+NB: UDP beacon (identity, models, VRAM, addr)
    NB-->>-NA: beacon ack / peer learned
    NA->>GW: register self + hardware
    GW->>+NA: POST /v1/chat/completions (Model B)
    NA->>NB: probe link (latency + bandwidth)
    NB-->>-NA: link class = 1GbE
    NA->>NA: VRAM broker (unload A, load B if needed)
    NA-->>-GW: streamed completion (SSE)
```

---

## Security

- Optional gateway API key (`auth.enabled`, `auth.gateway_api_key`) + admin key.
- Node-to-node trust: pairing approval required by default (`auth.require_pairing`).
- Trusted-node registration + revocation; discovery never implies trust.
- No arbitrary shell execution via remote management APIs.
- No cloud telemetry; everything stays on the LAN.
- Rate limiting + configurable request size limits.

---

## Known limitations

- `lms` CLI syntax is probed against the installed LM Studio version; unsupported syntax falls back gracefully.
- LM Studio's standard REST API does not expose distributed tensor/pipeline parallelism or speculative decoding; those require an alternate backend adapter (planned, not native).
- GPU temperature/utilization for AMD/Intel is best-effort; missing tooling yields `None`.
- Compilation on Windows requires the Windows SDK (`.lib` files) or `lld-link` + SDK libs.

---

## Directory structure

```
Temu Borg /
├── Cargo.toml              # Rust workspace manifest
├── Cargo.lock
├── .cargo/config.toml      # lld-link linker override
├── lm-swarm.toml           # generated runtime config
├── AGENTS.md               # coding conventions
├── README.md               # this file
├── daemon/
│   ├── Cargo.toml
│   ├── src/
│   │   ├── lib.rs          # daemon assembly + graceful shutdown
│   │   ├── main.rs         # CLI: --config, --init-config
│   │   ├── config.rs       # TOML config + validation
│   │   ├── identity.rs     # Ed25519 node ID, trust, auth
│   │   ├── store.rs        # SQLite persistence + schema.sql
│   │   ├── registry.rs     # model registry + role selection
│   │   ├── hardware/       # CPU/RAM/GPU probes
│   │   ├── lms/            # LM Studio CLI + REST adapter
│   │   ├── discovery/      # UDP beacon + mDNS stub
│   │   ├── link/           # latency + bandwidth prober
│   │   ├── control/        # swarm control, scheduler, VRAM broker
│   │   ├── data/           # gateway, router, streaming proxy
│   │   └── telemetry/      # WebSocket telemetry fan-out
│   └── tests/
├── frontend/
│   ├── package.json
│   ├── vite.config.js
│   ├── tailwind.config.js
│   ├── index.html
│   └── src/                # React + Tailwind UI
├── services/
│   ├── linux/lm-swarm.service
│   ├── windows/install-lm-swarm.ps1
│   ├── macos/io.lmswarm.node.plist
│   └── install.sh
└── docs/
    ├── ARCHITECTURE.md
    ├── API.md
    ├── CONFIG.md
    ├── LIMITATIONS.md
    ├── PAIRING.md
    └── SECURITY.md
```

---

## Roadmap

| Phase | Feature | Status |
|---|---|---|
| 1 | Foundation: Rust daemon, LM Studio detection, LAN discovery, registration, telemetry, config | Implemented |
| 2 | Unified inference: OpenAI gateway, affinity + load-balanced routing, streaming, roles | Implemented |
| 3 | Resource management: VRAM broker, safe unload/load, remote lifecycle, registry | Implemented |
| 4 | Advanced swarm: speculative decoding, pipeline/tensor split | Planned (adapters) |
| 5 | UI: patch-bay topology, telemetry console, command drawer | Implemented |

---

## License

MIT. See `LICENSE` (add one if you publish).