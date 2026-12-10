<p align="center">
  <img src="assets/temu-borg.png" alt="Temu Borg emblem" width="112" />
</p>

<h1 align="center">Temu Borg (<code>lm-swarm</code>)</h1>

<p align="center">
  <strong>Distributed Tailscale &amp; LAN AI Swarm Orchestrator, VRAM-Guarded OpenAI Gateway, Cross-Node MCP Router &amp; Multi-Agent Pipeline Engine</strong>
</p>

<p align="center">
  Turn every Ubuntu Linux, Windows 11, and macOS workstation with LM Studio or Ollama into one unified, self-healing AI mesh over Tailscale (<code>100.64.0.0/10</code> / MagicDNS) and LAN — proxied through a single <code>:8080</code> gateway with live GPU telemetry, anti-thrash VRAM guards, Sticky KV-Cache Affinity, server-enforced MCP tool approvals, and a streaming multi-agent Pipeline Runner UI.
</p>

<p align="center">
  <img src="docs/images/tailscale-swarm-mesh.png" alt="Temu Borg Tailscale AI Swarm Mesh Architecture" width="100%" />
</p>

---

## Table of Contents

- [Core Capabilities](#core-capabilities)
- [Visual Tour & Live Operator Console](#visual-tour--live-operator-console)
- [Live Swarm Topology Graph](#live-swarm-topology-graph)
- [Multi-Node Persistent Swarm Terminal](#multi-node-persistent-swarm-terminal)
- [Closed-Loop Agentic IDE](#closed-loop-agentic-ide)
- [System Architecture & Tailscale Single-Port Mesh](#system-architecture--tailscale-single-port-mesh)
- [VRAM Thrash Guard, Sticky KV-Cache Affinity & Node Drain](#vram-thrash-guard-sticky-kv-cache-affinity--node-drain)
- [Smart Routing, Tailnet Identity, NIC Telemetry & Fault Triage](#smart-routing-tailnet-identity-nic-telemetry--fault-triage)
- [Prefix KV Routing, MCP 2026-07-28, Trace Waterfall, Thermal Guard & RPC Assimilation](#prefix-kv-routing-mcp-2026-07-28-trace-waterfall-thermal-guard--rpc-assimilation)
- [Bidirectional Repo Memory Sync (`AGENTS.md` + `.temu-borg/memory.md`)](#bidirectional-repo-memory-sync-agentsmd--temu-borgmemorymd)
- [Distributed MCP Tool Execution Across Nodes](#distributed-mcp-tool-execution-across-nodes)
- [Multi-Agent Pipeline Executor](#multi-agent-pipeline-executor)
- [Multi-Protocol LAN Discovery & Link Quality Monitoring](#multi-protocol-lan-discovery--link-quality-monitoring)
- [Quick Start & Service Installation](#quick-start--service-installation)
- [Configuration & Environment Variables](#configuration--environment-variables)
- [API Reference](#api-reference)
- [Security Model](#security-model)
- [Testing & Verification](#testing--verification)
- [Directory Structure](#directory-structure)
- [Known Limitations](#known-limitations)
- [License](#license)

---

## Core Capabilities

| Subsystem | What It Delivers |
|---|---|
| **Tailscale & Multi-Path Mesh** | Auto-discovers online `100.64.0.0/10` peers via `tailscale status --json` + MagicDNS, alongside UDP broadcast/multicast, IPv6, and mDNS (`_lm-swarm._tcp.local.`). Non-blocking startup + async Tailscale IP detection. |
| **Single-Port `:8080` SSE Proxy** | Binds `0.0.0.0:8080` and proxies `/v1/chat/completions` (full incremental `text/event-stream` SSE streaming) through the peer's `:8080` gateway (`proxy_via_gateway = true`) so workers never need `:1234` / `:11434` exposed directly. |
| **VRAM Thrash Guard & RAII Tracking** | Enforces Warm-Node First priority, per-node `lock_loaded_model` & `pinned_models`, atomic VRAM floor (`15%` or `1536 MB`), `120s` reload cooldown, busy-warm `5s` queue with race-free Tokio `Notify` wakeup, and RAII `ActiveRequestGuard` slot accounting. |
| **Sticky KV-Cache Affinity & Failover** | Pins `session_id` / `pipeline_stage_key` / `affinity_key` turns, tool-call round trips, and critique retries to the same warm worker node — breaking affinity **only** on `draining` or `degraded` status (3-failure circuit breaker). |
| **Semantic + Link-Weighted Auto-Routing** | `"model": "auto"` scores each request (prompt tokens, code/diff density, tool count, system prompt) into `light` / `standard` / `heavy`, picks a model that can hold the prompt, then debits relayed Tailscale paths, RTT, jitter, and packet loss before the node is chosen. Explicit model ids and `swarm/<role>` aliases are unchanged. |
| **Tailnet Identity & Read-Only Kill Switch** | Resolves `100.64.0.0/10` callers through the tailscaled LocalAPI socket (then `tailscale whois`) with a 60 s cache and `lan:<ip>` fallback, stamps the label on `/api/swarm/tail`, and offers one atomic switch (`GET/POST /api/mcp/lockdown`) that blocks every `mutating`/`restricted` MCP tool swarm-wide (`423 Locked`) while read-only tools and inference keep running. |
| **NIC Telemetry & Fault Triage** | Each heartbeat adds `rx_bps` / `tx_bps` / link speed / saturation percent from `sysinfo` counters; the Topology rig cards show a NIC bar separate from `Relay` degradation. A 180-sample ring buffer per node feeds `POST /api/nodes/{id}/triage`, where a healthy warm peer returns a two-sentence hypothesis and one read-only diagnostic command that can be staged into that node's terminal without pressing Enter. |
| **Prefix-Hash KV Routing & Live TTFT/TPOT** | Hashes the canonical prompt head (system messages + tool definitions + first user turn) into a bounded LRU, so a request whose prefix a node already holds gets a score boost below an explicit pin and above cold peers. Real streaming TTFT (dispatch -> first non-empty SSE delta) and TPOT (mean inter-token decode) feed an EWMA per `(node, model)` into routing and into `/api/swarm/tail`. |
| **MCP 2026-07-28, `ttlMs` Cache & Async Tasks** | Reads `Mcp-Method` / `Mcp-Name` headers in middleware, before the JSON-RPC body is parsed, to enforce the read-only lockdown. Honors `ttlMs` / `cacheScope` on cached `tools/list` catalogs (`POST /api/mcp/cache/invalidate`). Long tool calls become daemon-managed tasks (`GET/DELETE /api/mcp/tasks/{id}`, SSE `/stream`) with process-group teardown. |
| **W3C Trace Waterfall** | `traceparent` is parsed or generated on `:8080`, propagated to peer hops, and injected into MCP `_meta`. Spans (`auto_classify`, `prefix_lookup`, `tailscale_proxy`, `llm_ttft`, `llm_decode`, `mcp_exec`, `pipeline_stage`, `critic_loop`) land in SQLite (WAL, bounded by count and TTL) and render in a Gantt drawer in the console. |
| **Thermal & Power-Aware Routing** | Native NVML polling (dynamically loaded, falling back to `nvidia-smi` throttle reasons, then sysfs/CIM) captures temperature, power draw vs limit, and active throttle flags per GPU. A throttled or power-capped GPU loses router points, so interactive streaming steers to cool headroom unless an explicit pin holds. |
| **On-Demand RPC Assimilation** | `POST /api/swarm/assimilate` runs a pre-flight gate (binaries, reachability, per-node VRAM floor plus pooled coverage), drains the workers, launches `rpc-server` bound to a tailnet/LAN address, and starts `llama-server --rpc` on the coordinator. Release, idle timeout, child crash, and shutdown all tear the tree down and un-drain. |
| **Distributed MCP Host & Tool Router** | Advertises local stdio/HTTP MCP servers + built-in sandboxed tools at `GET /api/mcp/tools`, routes `node::tool` or OS/role calls across nodes, validates JSON schemas, enforces allowlists/denylists, kills timed-out process groups (`30s`), and requires server-issued single-use `approval_id` grants for `mutating`/`restricted` tools. |
| **Multi-Agent Pipeline Executor** | Executes JSON/YAML specs (`POST /api/pipelines/run`) with a Pre-Flight Capability Gate, compact `PipelineContext` scratchpad, bounded `Architect -> Coder <-> Critic` critique loops (`max_iterations = 3`), timeout-isolated parallel fan-out, and 10 live SSE events. |
| **Vite + React Operator Console** | Dual dark palettes (**Copper-Slate** & **Lavender-Olive**), tactile switch controls, drag-resizable collapsible panes, **Zen Focus** (`Ctrl+Shift+Z`), fuzzy **Command Palette** (`Ctrl+Shift+P` / `Alt+K`), segmented **VRAM Thrash-Guard** meters (`15% / 1536 MB` floor), horizontal pipeline stepper, inline MCP approval banner, and toast stack. |
| **Live Swarm Topology Graph** | Interactive pan/zoom SVG + HTML rig map (`Topology` view tab) with **Fit to View**, **Radial** & **Pipeline** auto-layouts, persisted node coordinates, Tailscale `rtt_ms` & `Direct`/`Relay` link pills, real-time color-coded traffic pulses from `/api/swarm/tail`, traffic filter + rolling hop ticker, and inline node quick-action inspector popover. |
| **Multi-Node Persistent Swarm Terminal** | Decoupled PTY lifecycle (`@xterm/xterm@6` WebGL/DOM) with 128 KB UTF-8-safe scrollback ring buffer & `last_seq` delta replay, process-group cleanup (`killpg`/Job Objects), horizontal/vertical splits, **Broadcast Input ("Sync Panes")**, OSC 133 **"Send to Coder"**, clickable compiler `file:line` jumps, `Ctrl+K` AI command bar, `Ctrl+F` search, and live **Swarm / MCP Tail** tab. |
| **Closed-Loop Agentic IDE** | Composer modes **Ask**, **Plan**, and **Agent**. Ask and Plan stay read-only. Agent runs a capped tool loop in the IDE workspace, verifies the project, repairs up to three times, and can roll the whole turn back from a checkpoint. |
| **Chat Output, Swarm Triage & Deterministic Diagnosis** | The center pane adds **Chat Output** and **Triage** tabs. **Diagnose** (composer) or **Diagnose this node** (topology inspector) runs a read-only, model-independent check of the coordinator, worker gateway, real model backend, loaded model, and job eligibility. Triage shows the five-step route, the first blocker, measured facts, and per-GPU VRAM. Natural prompts such as “Why is this node not taking jobs?” use the same path. |

---

## Visual Tour & Live Operator Console

Every node runs `lm-swarm` (`daemon/`). The installed daemon serves the built Vite + React console at `http://127.0.0.1:8080/`; `:5173` is only for Vite development. It streams real-time CPU thermals (`k10temp` / `coretemp` / `hwmon`), per-card GPU VRAM/fan/utilization (`nvidia-smi` / sysfs), measured RAM (`sysinfo`), peer operational state (`online` / `draining` / `degraded`), link quality, and live multi-agent pipelines.

### Wide Desktop & Responsive Narrow Layouts

The top bar displays gateway health, CPU temperature/fan speed, each GPU individually (never summed across heterogeneous cards), and measured system RAM alongside LM Studio's GPU offload mode (`gpu ratio`). When resized to a narrow window, all panes and telemetry cards reflow cleanly:

![Temu Borg console on a wide window, with per-GPU VRAM, measured RAM, run mode, and agent tools](docs/images/ui-desktop.png)

![Temu Borg console on a narrow window](docs/images/ui-narrow.png)

### Swarm Nodes, Telemetry & Live Hardware Dashboard

The **Nodes** panel exposes per-node `tailscale_ip`, live GPU VRAM gauges, warm model badges, editable `role` tags, advertised MCP tools with permission-tier badges, **Discover Tailscale**, **Drain / Pause**, **Lock Model**, **Test Inference**, and swarm-wide **Test Fan-Out**:

![Swarm node and telemetry dashboard](docs/images/dashboard.png)

### Agent Tools, Inline Workspace Artifacts & Refusal Transparency

In `direct`, `swarm`, `consensus`, or `resource-saver` modes, sandboxed agent loops run Bubblewrap + MCP tools and render generated artifacts (such as verified QR PNGs from `GET /v1/workspace/qr-<hex>.png`) inline beneath replies. If a model cannot fit alongside `vram.safety_margin_bytes` or `vram.ram_reserve_bytes`, `VramBroker` refuses cleanly with diagnostics instead of OOM-crashing LM Studio:

![A QR request in the chat. The reply names the PNG, and the picture is shown under it.](docs/images/chat-qr.png)

![Explicit VRAM broker refusal when a model exceeds safe GPU/memory headroom](docs/images/broker-refusal.png)

### Chat Output, Triage & "Diagnose this node"

The center workspace has two diagnostics tabs beside the file editor. **Chat Output** shows the full streamed transcript, tool cards, attachments, and trace links. **Triage** keeps the evidence for the selected run. Both share one run state: closing Chat Output does not cancel the reply, and reopening it shows the existing answer.
- **`Ctrl+Shift+O`** opens Chat Output; **`Ctrl+Shift+D`** opens Triage. The Command Palette has the same actions.
- **Diagnose** sits beside the composer. **Diagnose this node** sits in the topology inspector. A named node is resolved against the registry; an unknown name does not fall back to a different machine silently.
- The route strip is **Coordinator → Worker gateway → Model backend → Model loaded → Eligible for job**. Each step says Passed, Failed, Unknown, or Not checked, and the first blocker appears above the raw facts.
- The engine measures real state. It probes the model REST server, reads the trusted peer's signed node status, uses one GPU card at a time, and never treats a busy model as a failed one.
- Diagnosis is read-only. It does not run shell commands, restart services, change trust, load models, or apply repairs. Copy redacts credential-shaped values.

---

## Live Swarm Topology Graph

Switch the center workspace to **Topology** from the top header (or run **Open Swarm Topology** from the Command Palette via `Ctrl+Shift+P` / `Alt+K`) to inspect the entire Tailscale and LAN mesh in real time:

- **Interactive Canvas & Auto-Layouts**: Pan, scroll-wheel zoom, **Fit to View**, **Radial Layout** (coordinator-centered hub-and-spoke), **Pipeline Layout** (role-layered columns), and free drag positioning persisted in `localStorage`.
- **Rig Cards & Thrash-Guard Visibility**: Displays hostname, OS badge, Tailscale IP (`100.64.0.0/10`), **Coordinator** tag, live LED operational state (`online` / `draining` / `degraded`), **Model Locked** / **KV-Pinned** / `in_flight_requests` indicators, a 20-segment VRAM meter with a **15% / 1536 MB Thrash-Guard floor marker**, loaded models, role tags, and advertised MCP tool count.
- **Tailscale Paths & Directed Traffic Pulses**: Curved Bézier links render live `rtt_ms` + `Direct` / `Relay` status and animate directional pulses driven by `/api/swarm/tail` (`inference`, `mcp_call`, `mcp_result`, `pipeline_handoff`, `critique_loop`, and red dashed `failover` flashes), filterable via **All | Inference | MCP | Pipeline** alongside a rolling 10-hop ticker.
- **NIC Load vs. Path Health**: Rig cards carry a compact `RX/TX` row and a 1 px saturation bar (`idle` -> `saturated`) with a tooltip (`NIC 62% of 1 Gb/s · RX 74.2 MB/s · TX 12.1 MB/s`). A `LAN busy` pill appears only when local NIC load, not a WireGuard path, is the likely bottleneck; relayed cards are dimmed with a `relay` pill.
- **Inline Quick-Action Inspector**: Click any rig card to toggle **Drain / Pause**, toggle **Model Lock**, **Open Node Terminal**, run **Test Inference**, inspect advertised MCP tools and permission tiers, press **Diagnose this node** for the deterministic read-only route, or press **Run Triage** for a peer-generated root cause and command.

---

## Multi-Node Persistent Swarm Terminal

Built on `@xterm/xterm@6` with WebGL acceleration (automatic DOM fallback) and a decoupled daemon PTY registry ([`terminal.rs`](daemon/src/ide/terminal.rs)):

- **Browser-Resilient Sessions & 128 KB Ring Buffer**: PTY lifetimes are decoupled from WebSocket connections (`GET/POST/DELETE /api/terminal/sessions`, `WS /api/terminal/ws`). Refreshing the page or riding out a brief Tailscale drop reattaches with `last_seq` delta replay from a UTF-8-safe 128 KB scrollback buffer and reaps full process trees on explicit `DELETE` (Unix `killpg` + `/proc` tree cleanup; Windows Job Objects).
- **Multi-Node Splits & Broadcast Input**: Split panes horizontally or vertically across any trusted Linux or Windows Tailscale node (`bash`/`zsh`/PowerShell) and toggle **Broadcast Input ("Sync Panes")** with an active warning ring.
- **OSC 133 Command Capture, File Jumps & `Ctrl+K` AI Assist**: Shell integration emits OSC 133 prompt/output markers for one-click **"Send to Coder"**, clickable compiler `file:line` error jumps directly to CodeMirror, `Ctrl+K` OS-aware shell command generation, `Ctrl+F` terminal search, and a live **Swarm / MCP Tail** stream tab (`/api/swarm/tail`).

---

## Closed-Loop Agentic IDE

The assistant composer has a segmented **Ask | Plan | Agent** control. With tools on, those modes call `POST /v1/agent/completions` (`mode`, `max_steps`) against the IDE workspace (`ide.workspace_dir`, default `<data_dir>/ide-workspace`). Omitting `mode` keeps the previous `legacy` loop.

| Mode | What the model may do |
|---|---|
| **Ask** | `list_files`, `search_code`, `read_file`, `list_dir`. Writes and `run_command` are rejected. |
| **Plan** | The same read-only tools, then one JSON plan (`stack`, `create`, `modify`, `verify`, `steps`). Nothing is written until you press **Approve & Execute**, which switches to Agent. |
| **Agent** | Full loop, 25 steps by default. Before the first file change the daemon snapshots the workspace. After edits it runs the detected check (`cargo check --offline`, `npm run build`, `npx tsc --noEmit`, or `pytest -q`) and feeds a failure back for up to three repair cycles. |

Workspace tools stay inside the sandbox root and skip `.git/`, `node_modules/`, `target/`, and gitignored paths:

- `list_files(glob, max_results)` and `search_code(regex, path, max_matches)` return capped `file:line` hits.
- `read_file(path, start_line, end_line)` is 1-indexed and returns at most 250 lines plus the total line count.
- `edit_file(path, search_block, replace_block)` replaces an exact block, then a whitespace-normalized match, and returns nearby context when the block is missing or ambiguous.
- `write_file` and `delete_file` create parent directories or remove one file. `run_command` returns `{ exit_code, timed_out, stdout_tail, stderr_tail }` (last 100 lines, 60s default).

A compact repo map (about 2 KB) is added to the system prompt and refreshed after writes. Older `read_file`, `search_code`, and `run_command` results are collapsed to one line so a long generation stays inside a 6–12 GB KV cache. Local models can wrap calls in `<think>` blocks; a broken tool payload comes back as a tool error so the model can correct it.

The stream adds `phase_change`, `plan_ready`, `tool_start`, `tool_result`, `file_changed`, `verify_result`, `checkpoint_created`, and `turn_complete`. The console shows that as a collapsible timeline, refreshes the file tree and open buffers on `file_changed`, and pins a review bar (`N files changed (+added / -removed)`) with **View Diffs**, **Keep All**, and **Revert Turn**.

```http
GET  /api/ide/checkpoints/{turn_id}/diff
POST /api/ide/checkpoints/{turn_id}/revert
```

Both require the admin key and the loopback IDE surface (`ide.allow_remote` stays off unless you set it). Revert restores the turn's file backup and deletes files created after the snapshot. Inside a git work tree the snapshot also records `git write-tree` on a private index.

Plan and repair turns prefer the highest-VRAM healthy model for planner, architect, debugging, judge, and security roles. When `orchestrator.mode = "consensus"` (or the request sets `diff_review: true`), a final diff check fails the turn if it contains `BEGIN PRIVATE KEY` or `aws_secret_access_key`.

---

## System Architecture & Tailscale Single-Port Mesh

![Temu Borg Architecture Overview](docs/images/architecture-overview.svg)

Temu Borg separates four cooperating planes inside `lm-swarm`:

1. **Control Plane ([`daemon/src/control/`](daemon/src/control/swarm/mod.rs))**: Ed25519 node identity (`NodeId = SHA-256(pub_key)`), Tailscale/LAN discovery state, multi-path endpoint registry (`1 NodeId -> N PeerEndpoints`), continuous `HeartbeatMonitor`, weighted `SchedulingEngine`, atomic `VramBroker`, and SQLite WAL persistence ([`store.rs`](daemon/src/store.rs)).
2. **Data Plane ([`daemon/src/data/`](daemon/src/data/gateway/mod.rs))**: OpenAI-compatible `/v1/chat/completions`, `/v1/embeddings`, `/v1/models`, full incremental SSE pass-through streaming over `:8080` (`X-Accel-Buffering: no`, `Cache-Control: no-cache`), Sticky KV-Cache Affinity routing ([`routing.rs`](daemon/src/data/routing.rs)), and connect-phase-only failover.
3. **Orchestrator, Distributed MCP & Pipelines ([`orchestrator/`](daemon/src/orchestrator/mod.rs), [`mcp/distributed.rs`](daemon/src/mcp/distributed.rs), [`pipeline/`](daemon/src/pipeline/mod.rs))**: Pre-flight gated YAML/JSON multi-agent pipelines, cross-node MCP tool routing, server-side approval broker, per-GPU budgets, and circuit breakers.
4. **Integrated IDE & Telemetry ([`ide/`](daemon/src/ide/mod.rs), [`telemetry.rs`](daemon/src/telemetry.rs))**: Loopback-isolated workspace file explorer/editor, admin-authenticated PTY terminal WebSocket, and non-blocking `/telemetry` WebSocket stream.

---

## VRAM Thrash Guard, Sticky KV-Cache Affinity & Node Drain

![VRAM Thrash Guard and Sticky KV-Cache Affinity Flow](docs/images/vram-thrash-guard.png)

Multi-node LLM swarms fail in practice when routers ping-pong cold model loads or evict hot prompt KV caches. `lm-swarm` enforces six coordinated protections in [`routing.rs`](daemon/src/data/routing.rs) and [`vram_broker.rs`](daemon/src/control/vram_broker.rs):

1. **Sticky KV-Cache Affinity**: Attach `session_id`, `pipeline_stage_key`, or `affinity_key` (via request JSON body or `x-affinity-key` / `x-session-id` / `x-pipeline-stage-key` headers). All subsequent turns, MCP tool round trips, and critique retries pin to that same worker node so LM Studio keeps the prompt KV cache warm. Affinity breaks **only** if the node enters `draining` or `degraded`.
2. **Warm-Node First & Busy Wait Queue**: Already-loaded (`warm`) nodes strictly take priority over cold nodes. When a warm node hits `max_concurrency` (default `1` per GPU), incoming requests wait up to `warm_wait_window_ms` (default `5000 ms`) using race-free registered `tokio::sync::Notify` wakeups (`notified.as_mut().enable()`) before failing over to an eligible cold node.
3. **Model Pinning & Unoverridable Lock (`lock_loaded_model`)**: Nodes with `lock_loaded_model = true` or `pinned_models` refuse swaps in both the router and `VramBroker::ensure_model` (including RAM-offload paths).
4. **Atomic VRAM Floor & Swap Cooldown**: Before dispatching heavy contexts or loading cold models, the router and `VramBroker` atomically enforce free VRAM above `max(15% of total, 1536 MB)` (`vram_floor_percent = 15.0`, `vram_floor_min_mb = 1536`) and a per-node reload cooldown (`model_swap_cooldown_secs = 120`).
5. **RAII Concurrency Tracking**: `VramBroker::acquire_request_guard` holds an `ActiveRequestGuard` whose `Drop` implementation decrements `in_flight_requests` and notifies queued waiters across early returns, timeouts, dropped client SSE streams, and panics.
6. **Drain / Pause Mode & 3-Failure Circuit Breaker**: `POST /api/node/drain` or `POST /api/nodes/{id}/drain` immediately sets `draining = true`, rejects new local/routed dispatches (`503`), clears node affinity, and lets existing in-flight SSE streams finish cleanly. `3` consecutive probe/inference failures open the circuit breaker (`state = "degraded"`) until recovery.

---

## Smart Routing, Tailnet Identity, NIC Telemetry & Fault Triage

- **`model: "auto"` Pre-Flight ([`preflight.rs`](daemon/src/data/preflight.rs))**: Before the router runs, the gateway scores the request (prompt tokens, fenced code/diff density, `tools` count, system prompt size) into `light` / `standard` / `heavy` and picks a registry model that can hold the prompt. Explicit ids and `swarm/<role>` aliases are untouched.
- **Link-Weighted Node Selection ([`routing.rs`](daemon/src/data/routing.rs))**: Warm-Node First and VRAM headroom still rank first, then a node is debited for a relayed Tailscale path, RTT above 40 ms, jitter, and packet loss. A streaming request pays more than a batch request. A sticky `session_id` / `affinity_key` / `pipeline_stage_key` pin is never broken for a better link; only `draining` or a tripped breaker releases it.
- **Tailnet `whois` Identity ([`identity_whois.rs`](daemon/src/identity_whois.rs))**: A request from `100.64.0.0/10` is resolved through the tailscaled LocalAPI Unix socket, then the `tailscale whois` CLI (all platforms), with a 60 s TTL cache. An unresolved caller falls back to `lan:<ip>`. The label is stamped on `/api/swarm/tail` inference and MCP audit events.
- **Global Read-Only Kill Switch ([`lockdown.rs`](daemon/src/mcp/lockdown.rs))**: One atomic flag blocks every `mutating` and `restricted` MCP tool swarm-wide with `423 Locked`, on both `/api/mcp/execute` and `/api/mcp/dispatch`. `read_only` tools and all LLM inference are unaffected. The Operator Console header carries the switch in both palettes.
- **NIC Saturation Telemetry ([`nic.rs`](daemon/src/hardware/nic.rs))**: Each heartbeat adds `rx_bps`, `tx_bps`, link speed (Linux `/sys/class/net/*/speed` when the driver reports it), and saturation percent from two `sysinfo` counter samples. A backwards counter (interface reset) reports no rate instead of a fake spike.
- **Fault Triage ([`triage.rs`](daemon/src/control/triage.rs))**: A fixed 180-sample (about 3 minute) ring buffer per node records RTT, jitter, Tailscale path, CPU/GPU thermals, VRAM pressure, NIC load, and failure counts. On a 3-failure breaker trip, a `Direct -> Relay` flip, or an operator request, the window is sent to a healthy warm peer (never the faulted node), which returns a two-sentence hypothesis and one non-destructive OS-appropriate command. The Topology inspector shows both with **Stage in Node Terminal**, which types the command into that node's PTY without pressing Enter.

---

## Prefix KV Routing, MCP 2026-07-28, Trace Waterfall, Thermal Guard & RPC Assimilation

- **Cross-Session Prefix Cache ([`prefix_cache.rs`](daemon/src/data/prefix_cache.rs))**: `canonical_prefix_hash` canonicalizes the system messages, the `tools` definitions (key order independent), and the first user turn, then truncates to `prefix_cache.prefix_bytes`. A bounded LRU (`max_entries`, `ttl_secs`) maps the hash to `(node, model)`. The router adds `affinity_boost` points to that node: strictly below an explicit `affinity_key` / `session_id` / `pipeline_stage_key` pin, above cold or unmatched peers, never for `draining` / `degraded` nodes.
- **Live TTFT / TPOT ([`inference.rs`](daemon/src/data/gateway/inference.rs))**: the stream is observed, not guessed. TTFT is dispatch -> first non-empty SSE delta; TPOT is the mean gap between later deltas. Both feed an EWMA (`ewma_alpha`) per `(node, model)` that the router and `/api/nodes` expose, and inference tail events carry `prefix_cache_hit`, `ewma_ttft_ms`, `ewma_tpot_ms`, `trace_id`, and `span_id`.
- **MCP 2026-07-28 ([`mcp/mod.rs`](daemon/src/mcp/mod.rs))**: the gateway reads `Mcp-Method`, `Mcp-Name`, and `Mcp-Protocol-Version` in middleware, so a blocked `tools/call` is refused with `423 Locked` before the body is deserialized. A request without those headers falls through to the body check. Outgoing HTTP MCP calls send the same headers and advertise `2026-07-28`.
- **`ttlMs` Catalog Cache ([`catalog.rs`](daemon/src/mcp/catalog.rs))**: `tools/list` results are cached per worker or external server, honoring `ttlMs` and `cacheScope` with a configured default. `POST /api/mcp/cache/invalidate` drops one scope or everything.
- **Async MCP Tasks ([`tasks.rs`](daemon/src/mcp/tasks.rs))**: `POST /api/mcp/tasks` takes `{ tool, args, node_id?, timeout_ms?, approval_id? }` and answers `202` with a `task_id` and state (`queued` | `running` | `completed` | `failed` | `cancelled`); a `mutating` or `restricted` tool needs the same server-issued single-use `approval_id` as the synchronous route. `GET /api/mcp/tasks/{id}` reads it, `/stream` sends SSE snapshots until the terminal state, and `DELETE` cancels. `DELETE` first kills every command process group that task started (`killpg(SIGKILL)` on Unix, tree kill on Windows) and reports how many it signalled in `killed_process_groups`, then marks the task cancelled. A cancelled task stays cancelled. A command that runs on a peer has no local group; the peer still enforces its own timeout.
- **W3C Traces ([`trace.rs`](daemon/src/trace.rs))**: a caller `traceparent` is reused or a compliant `00-<32 hex>-<16 hex>-01` root is generated. `GET /api/traces` lists recent traces, `GET /api/traces/slow` lists traces at or over 1.5 s, and `GET /api/traces/{id}` returns the span tree with `start_ms` relative to the root. Chat responses carry `x-swarm-trace-id`. Spans are pruned by `traces.max_traces` and `traces.ttl_hours`.
- **Thermal Guard ([`nvml.rs`](daemon/src/hardware/nvml.rs), [`thermal.rs`](daemon/src/hardware/thermal.rs))**: NVML is loaded at runtime with `libloading`; a missing driver library degrades to `nvidia-smi` (`clocks_throttle_reasons.active`, `power.draw`, `power.limit`) and then to sysfs/CIM. A throttled GPU costs `thermal.throttle_penalty`, a power-capped one costs `thermal.power_cap_penalty`, and a reading above `thermal.hot_temperature_c` adds `hot_penalty_per_degree` per degree. The Topology card and inspector show the badge and the live `watts/limit`.
- **RPC Assimilation ([`assimilate.rs`](daemon/src/control/assimilate.rs))**: the state machine is `Idle -> Draining -> LaunchingRpc -> Active -> Releasing`. The pre-flight gate returns a structured refusal with one `check`/`ok`/`detail` row per condition instead of a partial start. Binds come from `rpc_bind_address`, so a wildcard is refused. Release, idle timeout, an exited child, and daemon shutdown all use the shared process-tree teardown and un-drain the workers.

---

## Bidirectional Repo Memory Sync (`AGENTS.md` + `.temu-borg/memory.md`)

Workspace memories live in SQLite (WAL + FTS5) and mirror into the files other agents already read. The sync runs both ways and is hash based.

- **Ledger (`<workspace>/.temu-borg/memory.md`)**: every memory for the workspace, grouped under `## Pinned`, `## Procedural`, `## Semantic` and `## Episodic`, ordered by pin, kind, title and id. Each entry is a machine-readable comment (`id`, `kind`, `pinned`, `tags`, a 16-char SHA-256 prefix), then `### <title>`, then the body, so Cursor, Cline, Freebuff and a human can read and edit it.
- **Managed digest (`AGENTS.md`)**: only the bytes between `<!-- temu-borg:memory:start -->` and `<!-- temu-borg:memory:end -->` are written — pinned rules, the highest-ranked procedural and semantic rules, and one pointer to the ledger. Text outside the markers stays byte-identical. A file without markers gets the block appended after a blank line. One unmatched or a duplicated marker is refused with `409 memory_sync_malformed_markers`, never a corrupted file.
- **Three-way reconciliation ([`sync.rs`](daemon/src/repo_memory/sync.rs))**: each row keeps `content_hash` and `last_synced_hash`, the content both sides last agreed on. The run compares SQLite and the file against that shared base, per entry. A file edit to a row SQLite did not touch is imported. An untagged `### <title>` is adopted as a new memory (`sync_source: file`) and re-exported with an id. No timestamp ever picks a winner, and an import never writes a file.
- **Conflicts**: when both sides changed differently, SQLite stays active, both versions go once to `.temu-borg/memory.conflicts.md` with timestamps, and the ledger keeps the file version until the two sides agree. The status stays `conflict` while a conflict is open, even after a restart, and the console never shows Synced until it is resolved.
- **Delete versus edit ([`store.rs`](daemon/src/store.rs))**: a missing ledger entry is ambiguous, so it is never treated as a delete. Deletes go through the REST/MCP path only (`DELETE /api/memories/{id}`), which records the deleted id in `memory_tombstones`. If the file later edits that id, the run reports a delete-versus-edit conflict and keeps the edit; it never resurrects the row.
- **Digest drift ([`agents_md.rs`](daemon/src/repo_memory/agents_md.rs))**: `last_digest_hash` is the baseline for the managed `AGENTS.md` block. If a person edits the block, the export reports the drift with the file path and leaves the bytes alone. It does not regenerate over human edits, and a file with no block is not drift.
- **Partial success**: the ledger and the digest are written separately. If the ledger lands and the `AGENTS.md` write fails, that ledger work stays, the report carries `skipped: true` with a reason, and the state stays `dirty`. A total failure is never reported for a half-written run.
- **Interruption recovery**: one write mutex per workspace, a unique temp file per write, and an atomic replace that re-checks the file it read before the rename. A file that changed in between is left untouched. The baseline advances only after a confirmed write, so an interrupted run recovers on the next sync.
- **Watcher and self-write guard ([`watcher.rs`](daemon/src/repo_memory/watcher.rs))**: `notify` watches `.temu-borg` with a 400 ms debounce. Every daemon write records its SHA-256, so its own writes never loop back. Writes are atomic (unique sibling temp file, then a guarded rename), and bytes outside the managed `AGENTS.md` block are never normalized, so LF, CRLF and a missing final newline survive.
- **Path jail ([`jail.rs`](daemon/src/repo_memory/jail.rs))**: the workspace is canonicalized and both files must resolve inside it. A symlink that escapes the root returns `403 memory_sync_outside_workspace` and writes nothing.
- **Lockdown**: `export` and `both` return `423 memory_sync_locked` while the read-only MCP lockdown is engaged. A background export skips with `skipped: true` instead of failing.
- **Console**: `Ctrl+Shift+P` / `Alt+K` → **Sync Workspace Memory** (or **Open Memory Inspector**) opens the drawer with the status pill, relative last sync, Sync Now, the Auto-Sync and `AGENTS.md` toggles, a conflict banner that names the log path, FTS-backed search, and inline create, pin and delete.

---

## Distributed MCP Tool Execution Across Nodes

![Distributed MCP Tool Execution Architecture across Tailscale Nodes](docs/images/distributed-mcp-mesh.png)

Every `lm-swarm` daemon can host local stdio or HTTP MCP servers (`[[tools.mcp]]`) alongside built-in workspace-jailed tools (`list_dir`, `read_file`, `write_file`, `edit_file`, `run_command`, `qr_generate`) and `memory_sync`, which flushes or pulls repo memory for a workspace (`mutating`, so it needs a single-use `approval_id` and is refused under lockdown):

- **Worker MCP Host Endpoints**:
  - `GET /api/mcp/tools` — advertises local tool names, JSON input schemas, server origin, OS, node roles, and inferred/configured permission tiers (`read_only` | `mutating` | `restricted`).
  - `POST /api/mcp/execute` — executes a tool locally after enforcing policy checks, schema validation, approval verification, timeout, and UTF-8 safe truncation (`32 KiB` default with `[TRUNCATED]` marker).
- **Coordinator Tool Router ([`SwarmToolRouter`](daemon/src/mcp/distributed.rs))**:
  - Supports explicit node targeting (`win-worker::mcp_screen_capture`) or automatic capability routing by `os` / `role` hints.
  - Dispatches remote calls over Ed25519-signed `POST http://<tailscale-ip>:8080/api/mcp/execute` and returns tool outputs to the calling LLM under the same Sticky KV-Cache Affinity key.
- **Hardened Execution Guardrails**:
  - **Server-Side Approval Enforcement**: `mutating` and `restricted` tools **cannot** bypass approval via raw `"approved": true` payloads on `POST /api/mcp/execute` or `/api/mcp/dispatch`. Unapproved calls create a pending request in `ApprovalBroker` and return `403 approval_required` with a server-issued single-use `approval_id` resolved via `POST /api/mcp/approvals/{approval_id}`.
  - **Allowlists / Denylists**: Supports exact names and `prefix*` wildcards persisted per node (`denylist` always wins).
  - **JSON Schema Validation**: Arguments are validated against `input_schema` (`400 invalid_args`) prior to tool execution.
  - **Zombie-Free Process Group Kill**: Commands and timeouts spawn in isolated Unix process groups (`process_group(0)`) with explicit `SIGKILL` of the entire tree (`kill_child_tree` + drop guard) on `30s` timeout or output-cap truncation.

---

## Multi-Agent Pipeline Executor

![Multi-Agent Pipeline Executor Workflow](docs/images/multi-agent-pipeline.png)

Define multi-stage agent graphs in JSON or YAML (`POST /api/pipelines/preflight`, `POST /api/pipelines/run`) — or launch the built-in **`Architect -> Coder -> Critic`** preset directly from the **Pipelines** tab in the React console:

- **Pre-Flight Capability Gate ([`preflight.rs`](daemon/src/pipeline/preflight.rs))**: Runs **before Stage 1 starts**. Validates that online, non-draining, healthy nodes satisfy every stage's `role`, `required_os`, `preferred_model` (or registered models), GPU VRAM headroom floor, and `required_mcp_tools`. Fails fast with structured `MissingCapability` diagnostics if any check fails.
- **Compact `PipelineContext` Scratchpad**: Passes rendered `{{goal}}`, `{{summaries}}`, `{{critique_feedback}}`, `{{last_output}}`, `{{tool_outputs}}`, and `{{stage.<id>.output}}` artifacts between stages rather than ballooning raw chat history.
- **Bounded Critique Loops & Global Step Ceiling**: When a `critic` stage returns `status: "revise"` with `loop_back_to: "coder"`, the executor loops back with `Sticky KV-Cache Affinity` preserved. Enforces both per-stage `max_iterations` (default `3`) and a hard global step ceiling so cyclic graphs always terminate cleanly with `loop_limit_reached: true`.
- **Timeout-Isolated Parallel Fan-Out**: `ParallelGroup` steps execute all branches concurrently via `join_all` with per-branch timeouts so one offline Tailscale rig never aborts sibling branches.
- **Live Streaming & 10 SSE Events**: `GatewayStageCompleter` streams upstream tokens incrementally in real time, emitting `preflight_result`, `pipeline_started`, `stage_assigned`, `token_chunk`, `tool_call_dispatched`, `tool_call_approval_needed`, `tool_call_result`, `node_failover`, `loop_retry`, and `pipeline_finished`.

```yaml
name: Architect -> Coder -> Critic
max_iterations: 3
require_approval_for_mutating: true
stages:
  - stage_id: architect
    role: architect
    timeout_ms: 120000
    max_tokens: 1024
    system_prompt: "Design a concise implementation plan."
    input_template: "Goal:\n{{goal}}"
  - stage_id: coder
    role: coder
    required_os: linux
    timeout_ms: 180000
    max_tokens: 2048
    system_prompt: "Implement the architecture cleanly."
    input_template: "{{summaries}}\n{{critique_feedback}}"
  - stage_id: critic
    role: critic
    loop_back_to: coder
    max_iterations: 3
    timeout_ms: 120000
    max_tokens: 1024
    system_prompt: "Return JSON {\"status\":\"ok\"|\"revise\",\"feedback\":\"...\"}."
    input_template: "{{stage.coder.output}}"
```

---

## Multi-Protocol LAN Discovery & Link Quality Monitoring

![Multi-Protocol LAN Discovery and Multi-Path Failover](docs/images/multipath-discovery.svg)

![Continuous Link Quality Monitoring and Peer Availability Lifecycle](docs/images/link-quality-lifecycle.svg)

- **Discovery Protocols**: Tailscale CLI + CGNAT probing (`discovery/tailscale.rs`), UDP directed subnet broadcast + IPv4/IPv6 multicast (`discovery/beacon.rs`), mDNS `_lm-swarm._tcp.local.` (`discovery/mdns.rs`), manual MagicDNS/IP seeds, and optional `/proc/net/arp` diagnostics.
- **One Logical `NodeId`, Many Paths**: Discovering the same machine over Tailscale, Ethernet, Wi-Fi, IPv4, and IPv6 attaches multiple `PeerEndpoint`s under one `NodeId` (`MAX_PEERS = 256`, `MAX_ENDPOINTS_PER_PEER = 8`) persisted in SQLite (`peer_endpoints`). The live route prefers the lowest-RTT healthy path and moves to a saved backup address when the primary stops answering.
- **Restart and reconnect**: Discovered and manually added peers, including LAN, Tailscale, and MagicDNS addresses, are reloaded from SQLite after a reboot. A dropped peer stays on its card as `reconnecting` and is probed on a jittered backoff (`1s`, `2s`, `5s`, `15s`, then `30s`). Three missed heartbeats are required before that change. Inter-node HTTP uses a 3s connect timeout, a 15s TCP keepalive, and a long idle timeout so a slow prefill is not treated as a disconnect. A request that fails before the first token is tried on the next healthy node; bytes already streamed to the client are not replayed.
- **32-Sample `EndpointQualityTracker`**: Measures real median/min/max RTT, jitter, packet loss, TCP connect latency, and 1 MiB `/api/node/probe` throughput (`Mbps`), driving hysteresis path switching (`15s` cooldown, `0.12` margin) and TCP connect-phase-only failover.

---

## Quick Start & Service Installation

See [`SWARM_NODE_SETUP.md`](SWARM_NODE_SETUP.md) for a step-by-step Linux/Windows firewall, LM Studio, and Ollama checklist.

### 1. Build Daemon & Frontend

```bash
# Build release binary
cargo build --release

# Build frontend production bundle
cd frontend && npm install && npm run build && cd ..
```

### 2. Install & Run on Ubuntu Linux

`services/install.sh` makes a fresh install **local-only** (`127.0.0.1:8080`, `allow_plaintext_lan = false`). Pass `--share lan` or `--share tailscale` to expose the gateway; the installer previews the bind address, interfaces, key requirements and the exact firewall commands, but changes no firewall rule unless you also pass `--apply-firewall`. Existing configs keep their settings on upgrade. The unit waits for `network-online.target` and `tailscaled.service`, then uses `Restart=always`, `RestartSec=3`, and no start-rate limit:

```bash
# Recommended on desktop/workstation rigs: systemd --user service (sees user's `lms` CLI & LM Studio)
# --build compiles release first; --inference-url optionally points to Ollama (:11434) or LM Studio (:1234)
services/install.sh --user --build \
  --config lm-swarm.toml \
  --seed gamingpc.tail1234.ts.net:8080 \
  --gateway-key <shared_gateway_key> \
  --admin-key <shared_admin_key>

# Optional Ollama backend on a Linux worker:
services/install.sh --user --build --inference-url http://127.0.0.1:11434/v1

# System-wide service (installs to /opt/lm-swarm, config in /etc/lm-swarm/lm-swarm.toml):
services/install.sh --build

# The installer copies frontend/dist into the user data directory, so the
# installed daemon serves the console at http://127.0.0.1:8080/.
# Desktop development launcher (daemon + Vite console at :5173):
./launch.sh
```

### 3. Install & Run on Windows 11

Requires `lm-swarm.exe` built natively on Windows (`cargo build --release`) and [WinSW](https://github.com/winsw/winsw/releases) (`winsw.exe`) placed beside `services/windows/install-lm-swarm.ps1`. The installer sets delayed auto-start and restarts the service 3 seconds after a crash. `-DisableNicPowerSave` turns off sleep on active physical adapters:

```powershell
# Elevated PowerShell: opens Windows Defender Firewall for Tailscale (100.64.0.0/10) + LocalSubnet
.\services\windows\install-lm-swarm.ps1 `
  -Seed "livingroom-ms-7e51:8080" `
  -GatewayKey "<shared_gateway_key>" `
  -AdminKey "<shared_admin_key>"

# Optional Ollama backend or loopback-only opt-out:
.\services\windows\install-lm-swarm.ps1 -InferenceUrl "http://127.0.0.1:11434/v1"
.\services\windows\install-lm-swarm.ps1 -Loopback
```

### 4. macOS & Manual Run

- **macOS**: `services/install.sh` installs the LaunchDaemon plist (`services/macos/io.lmswarm.node.plist`) and supports `--build`, `--inference-url`, `--seed`, `--gateway-key`, `--admin-key`, `--share`, and `--loopback`.

### Two-node setup

![First-run two-node guide](docs/images/two-node-guide.png)

1. **Install node A locally.** `services/install.sh --user --build` keeps the gateway on `127.0.0.1:8080`. Open `http://127.0.0.1:8080` and set the gateway and admin keys from `lm-swarm.toml` in the header.
2. **Connect a model backend.** Start LM Studio or Ollama, then `services/install.sh --user --inference-url http://127.0.0.1:1234/v1` (or `:11434/v1`). The first-run guide shows `GET /health` and the loaded models; load one model before continuing.
3. **Share node A and install node B.** Rerun node A with `services/install.sh --user --share lan` (review the preview, add `--apply-firewall` only if you accept the rules). On node B run the same install plus `--seed <node-A-ip>:8080`.
4. **Approve node B.** Open **Nodes** on node A and approve the pending peer. Discovery only finds peers; it never grants trust. Until approval, the peer stays in the pending list.
5. **Send one test prompt.** Use the first-run guide's **Send** button or the chat panel. The response headers name the node that served it (`x-swarm-node-name`); the trace drawer shows the routing reason.

Support and verification:

| Platform | Install | Launch | Verified command |
| --- | --- | --- | --- |
| Ubuntu Linux | `services/install.sh --user --build` | systemd user unit | `systemctl --user status lm-swarm`, `curl -s localhost:8080/health` |
| Windows 11 | `services/windows/install-lm-swarm.ps1` (WinSW + Windows SDK) | WinSW service | `cargo build --release`, then the service's health URL |
| macOS | `services/install.sh --build` (LaunchDaemon) | launchd | `launchctl list | grep lmswarm`, health URL |

CI runs Linux Rust checks, Windows `cargo check`/`build`, macOS (build plus startup smoke), and the frontend typecheck, tests, and production build. Live LM Studio, Ollama and real-GPU checks are labeled separately in [`docs/PLATFORMS.md`](docs/PLATFORMS.md); fixture backends cover the CI smoke path.

- **Manual foreground run**:
  ```bash
  ./target/release/lm-swarm --init-config lm-swarm.toml
  ./target/release/lm-swarm --config lm-swarm.toml
  ```

### 5. Connect Any OpenAI Client

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://<tailscale-or-lan-ip>:8080/v1",
    api_key="<gateway_api_key>",
)
resp = client.chat.completions.create(
    model="swarm/coder",  # or any loaded/discovered model id
    messages=[{"role": "user", "content": "Refactor this module"}],
    extra_body={"session_id": "editor-session-42"},  # Sticky KV-Cache Affinity
    stream=True,
)
for chunk in resp:
    print(chunk.choices[0].delta.content or "", end="", flush=True)
```

---

## Configuration & Environment Variables

`lm-swarm --init-config lm-swarm.toml` writes a `0600` config file with generated API keys. Existing configs upgrade seamlessly with defaults for newly added fields ([`docs/CONFIG.md`](docs/CONFIG.md)):

```toml
[node]
name = "lm-swarm-node"
inference_port = 1234
inference_url = null                    # e.g. "http://127.0.0.1:11434/v1" for Ollama

[gateway]
bind_addr = "127.0.0.1:8080"          # local-only default; share with --share lan
allow_plaintext_lan = false            # set true only for non-loopback HTTP without TLS
proxy_via_gateway = true                # proxy peer inference through :8080 SSE gateway
request_timeout_secs = 300
max_request_body_bytes = 16777216       # 16 MiB
rate_limit_rps = 0                      # 0 disables per-IP rate limiter

[discovery]
enabled = true
broadcast_port = 9101
broadcast_interval_secs = 5
peer_timeout_secs = 30
probe_timeout_ms = 2000
mdns = false
manual_peers = []                       # ["100.64.0.10:8080", "win-rig.ts.net:8080"]
multicast = true
ipv6 = true
tailscale_enabled = true
tailscale_poll_interval_secs = 30
tailscale_peer_port = null              # null reuses gateway port (8080)

[scheduling]
profile = "model-affinity"              # performance-first | lowest-latency | balanced
                                        # vram-conservation | model-affinity | manual
concurrency_limit_per_node = 1
vram_floor_percent = 15.0
vram_floor_min_mb = 1536
warm_wait_window_ms = 5000

[vram]
safety_margin_bytes = 2147483648        # 2 GiB
load_timeout_secs = 300
unload_timeout_secs = 120
model_swap_cooldown_secs = 120
ram_reserve_bytes = 0                   # 0 leaves 2 GiB for the host OS

[auth]
enabled = true
gateway_api_key = "<generated>"
admin_api_key = "<generated>"
trusted_nodes = []

[[tools.mcp]]
name = "filesystem"
transport = "stdio"                     # stdio | http
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/workspace"]
permission_tier = "read_only"           # read_only | mutating | restricted
timeout_secs = 30
max_output_bytes = 32768
tool_tiers = { write_file = "mutating", edit_file = "mutating" }

[[tools.mcp]]
name = "ntopng"
transport = "http"                      # external LAN MCP server (e.g. a Raspberry Pi)
url = "http://192.168.1.50:3001/mcp"
external = true                         # pinned to read_only; cannot widen permission tiers
timeout_secs = 20
max_output_bytes = 32768
breaker_failures = 3                    # consecutive failures before the breaker opens
breaker_cooldown_secs = 30
```

Supported runtime environment overrides:
- `LM_SWARM_BIND_ADDR` · `LM_SWARM_ALLOW_PLAINTEXT_LAN` · `LM_SWARM_PROXY_VIA_GATEWAY`
- `LM_SWARM_INFERENCE_URL` · `LM_SWARM_INFERENCE_PORT`
- `LM_SWARM_TAILSCALE_ENABLED` · `LM_SWARM_TAILSCALE_POLL_INTERVAL_SECS` · `LM_SWARM_TAILSCALE_PEER_PORT`
- `LM_SWARM_IDE_ALLOW_REMOTE`

---

## API Reference

Full schema details live in [`docs/API.md`](docs/API.md).

| Surface | Endpoint | Method | Auth | Purpose |
|---|---|---|---|---|
| **Health** | `/health` | `GET` | none | Local health, `node_id`, `state`, `draining`, thermals, VRAM telemetry |
| **OpenAI Gateway** | `/v1/models` | `GET` | gateway / signed node | Merged local + trusted peer model inventory |
| **OpenAI Gateway** | `/v1/chat/completions` | `POST` | gateway / signed node | Routed chat completion (incremental SSE streaming, Sticky KV Affinity, failover, or local-only proxy) |
| **OpenAI Gateway** | `/v1/agent/completions`, `/v1/embeddings` | `POST` | gateway / signed node | Sandboxed agent loop (`mode`: `ask` / `plan` / `agent`) & embeddings |
| **IDE checkpoints** | `/api/ide/checkpoints/{turn_id}/diff`, `/api/ide/checkpoints/{turn_id}/revert` | `GET` / `POST` | admin key, loopback | Unified diff for one agent turn, and atomic revert of that turn |
| **Orchestrator** | `/orchestrator/{status,agents,workflows,tasks,gpus,metrics,circuit-breakers}` | `GET` / `POST` | gateway / signed node | DAG multi-agent orchestration & circuit breakers |
| **Pipelines** | `/api/pipelines/presets` | `GET` | gateway or admin | Built-in pipeline templates (`Architect -> Coder -> Critic`) |
| **Pipelines** | `/api/pipelines/preflight` | `POST` | gateway or admin | Pre-Flight Capability Gate validation before Stage 1 |
| **Pipelines** | `/api/pipelines/run` | `POST` | gateway or admin | Run JSON/YAML pipeline with live SSE stream (10 events) |
| **Pipelines** | `/api/pipelines/{id}`, `/api/pipelines/{id}/events` | `GET` | gateway or admin | Snapshot & live SSE replay/subscription |
| **MCP Worker Host** | `/api/mcp/tools` | `GET` | worker signed / any key | Local MCP & builtin tool schemas + permission tiers |
| **MCP Worker Host** | `/api/mcp/execute` | `POST` | worker signed / any key | Execute tool locally (allowlist/denylist, schema validation, single-use `approval_id`) |
| **MCP Coordinator** | `/api/mcp/registry` | `GET` | admin key | Swarm-wide MCP tool registry & pending approvals |
| **MCP Coordinator** | `/api/mcp/dispatch` | `POST` | admin key | Dispatch `node::tool` or OS/role tool call across Tailscale nodes |
| **MCP Approvals** | `/api/mcp/approvals/{approval_id}` | `POST` | gateway or admin | Approve or deny a pending `mutating`/`restricted` MCP tool call |
| **MCP Lockdown** | `/api/mcp/lockdown` | `GET` / `POST` | admin key | Read the swarm-wide read-only kill switch, or set `{"engaged": true}` / `{"engaged": false}` |
| **Auto Routing** | `/v1/chat/completions` with `"model": "auto"` | `POST` | gateway / signed node | Pre-flight tier (`light` / `standard` / `heavy`) with automatic model and node selection |
| **Diagnose** | `/api/diagnose` | `POST` | admin key | Deterministic, read-only route check for one node and optional pipeline run; accepts no arbitrary address and runs no repair |
| **Fault Triage** | `/api/nodes/{id}/triage` | `POST` | admin key | Pack the node's telemetry ring and ask a healthy warm peer for a hypothesis and one diagnostic command |
| **Traces** | `/api/traces`, `/api/traces/slow`, `/api/traces/{trace_id}` | `GET` | admin key | Recent W3C traces, slow traces (>= 1.5 s), and the span tree with relative `start_ms` |
| **Memories** | `/api/memories`, `/api/memories/{id}` | `GET` / `POST` / `PATCH` / `DELETE` | admin key | List (`q` uses FTS5), create, update and delete one workspace memory |
| **Repo Memory Sync** | `/api/memories/sync/status`, `/api/memories/sync`, `/api/memories/sync/config` | `GET` / `POST` / `PATCH` | admin key | Sync state, manual `export`/`import`/`both` with counts (`423` under lockdown, `409` for malformed `AGENTS.md` markers), and per-workspace toggles |
| **MCP Async Tasks** | `/api/mcp/tasks`, `/api/mcp/tasks/{id}`, `/api/mcp/tasks/{id}/stream` | `GET` / `POST` / `DELETE` / `SSE` | admin key | Create (with an optional single-use `approval_id`), read, stream, and cancel a daemon-managed long MCP call; `DELETE` kills the task's process groups at once |
| **MCP Catalog Cache** | `/api/mcp/cache/invalidate` | `POST` | admin key | Drop cached `tools/list` catalogs by `scope` (`worker` / `external`) or all |
| **RPC Assimilation** | `/api/swarm/assimilate`, `/api/swarm/assimilate/status`, `/api/swarm/assimilate/release` | `GET` / `POST` | admin key | Start a pooled RPC cluster (409 with per-check refusal), read its state, release it |
| **Node Admin** | `/api/nodes`, `/api/nodes/{add,discover-tailscale,test-fanout}` | `GET` / `POST` | admin key | List peers (`tailscale_path`, `rtt_ms`, VRAM, MCP tools), register MagicDNS/IP peers, trigger Tailscale discovery, fan-out test |
| **Node Controls** | `/api/nodes/{id}/{trust,connect,disconnect,reconnect,endpoints,drain,settings,test-inference}` | `POST` | admin key | Trust, drain/pause, lock/pin models, edit roles/allowlists, probe inference |
| **Diagnostics & Roles** | `/api/network/diagnostics`, `/api/roles`, `/api/scheduling` | `GET` / `POST` | admin key | Adapter/Tailscale diagnostics, role bindings, scheduling profile |
| **Swarm Terminal** | `/api/terminal/sessions`, `/api/terminal/sessions/{id}`, `/api/terminal/ws` | `GET`/`POST`/`DELETE`/`WS` | admin key | Persistent PTY registry, spawn/kill process-group trees, reattach with 128 KB ring buffer `last_seq` replay |
| **Swarm Traffic Tail** | `/api/swarm/tail`, `/api/swarm/tail/ws` | `GET` (SSE) / `WS` | gateway or admin | Live directed traffic stream (`source_node_id`, `target_node_id`, `traffic_type`, `model`, `tool_name`, `latency_ms`, plus `tier`, `link_penalty`, and `caller_identity` when known) |
| **Telemetry** | `/telemetry` | `WS` | first-frame `{"api_key":...}` | Real-time GPU/CPU/VRAM, link-quality, and workflow stream |
| **Peer Mesh** | `/api/node/{identity,probe,status,trust,models,models/load,models/unload,drain}` | `GET` / `POST` | beacon / Ed25519 sig | Identity advertising, throughput probe, signed peer lifecycle & local drain |

---

## Security Model

- **Discovery != Trust**: Valid Tailscale/UDP/mDNS beacons never grant scheduling or lifecycle access until explicitly approved (`POST /api/nodes/{id}/trust`, `/connect`, or `auth.trusted_nodes`).
- **Cryptographic Signatures & Replay Protection**: Beacons and peer API calls carry Ed25519 signatures checked against skewed timestamps (`<= 60s` API / `<= 120s` beacon) and a replay nonce cache.
- **Server-Side MCP Approval Grants**: External `approved: true` booleans are ignored for `mutating`/`restricted` tools; execution requires consuming a server-issued single-use `(approval_id, tool, node_id)` grant from `ApprovalBroker`.
- **Loopback-Isolated IDE & Jailed Execution**: File explorer and PTY WebSocket bind strictly to loopback unless `ide.allow_remote = true`, while agent commands run inside Bubblewrap or a cleared-env workspace jail with process-group kills on timeout.

---

## Testing & Verification

```bash
# Strict lint across daemon & integration tests
cargo clippy --workspace --all-targets -- -D warnings

# Run all 620 Rust tests (598 unit + 17 network_resilience + 4 qr + 1 shutdown)
cargo test --workspace

# Frontend TypeScript check, unit tests (69 tests), and production Vite build
cd frontend && ./node_modules/.bin/tsc --noEmit && npm test && npm run build
```

---

## Directory Structure

```text
Temu_Borg/
├── Cargo.toml / Cargo.lock
├── README.md
├── SWARM_NODE_SETUP.md             # Linux/Windows Tailscale, firewall, Ollama & MCP guide
├── launch.sh                       # Desktop daemon + console launcher
├── assets/                         # Temu Borg emblem (SVG/PNG)
├── daemon/
│   ├── tests/
│   │   ├── network_resilience.rs   # Multi-path, Tailscale, failover & security tests
│   │   ├── qr.rs
│   │   └── shutdown.rs
│   └── src/
│       ├── lib.rs / main.rs / config.rs / identity.rs / store.rs / registry.rs
│       ├── control/                # swarm/, scheduler.rs, vram_broker.rs, heartbeat_monitor.rs
│       ├── data/                   # gateway/ (inference, nodes, node_api), routing.rs, streaming.rs
│       ├── discovery/              # interfaces.rs, beacon.rs, mdns.rs, tailscale.rs
│       ├── link/                   # multipath.rs, probe.rs, quality.rs
│       ├── mcp/                    # mod.rs (stdio/HTTP client), distributed.rs (host + approval broker)
│       ├── repo_memory/            # memory ledger codec, AGENTS.md digest, sync engine, watcher, hub
│       ├── pipeline/               # schema.rs, yaml.rs, preflight.rs, executor.rs
│       ├── tools/                  # builtin.rs, ide_loop.rs, repo_map.rs, sandbox.rs, agent.rs
│       ├── orchestrator/           # DAG planner, GPU admission, judges, breakers
│       └── ide/                    # fs.rs, checkpoint.rs, terminal.rs, tail.rs
├── frontend/
│   ├── src/
│   │   ├── components/             # SwarmTopologyView, TerminalPanel, NodeManagement, PipelineRunner, CommandPalette, TactileSwitch, ToastStack
│   │   └── lib/                    # api.ts, memoryApi.ts, store.tsx, terminalHelpers.ts, topologyHelpers.ts
│   └── tests/                      # terminalHelpers.test.ts, topologyHelpers.test.ts
├── services/
│   ├── install.sh                  # Linux (systemd user/system) & macOS installer
│   ├── linux/
│   ├── macos/
│   └── windows/install-lm-swarm.ps1 # Windows WinSW + Defender Firewall installer
└── docs/
    ├── API.md / CONFIG.md / ARCHITECTURE.md / SECURITY.md / ...
    └── images/                     # Console screenshots + Tailscale/VRAM/MCP/Pipeline diagrams
```

---

## Known Limitations

- **No Cross-Node Tensor Splitting for LM Studio**: LM Studio executes each completion on a single node; parallel pipeline branches and concurrent chat requests scale across nodes. Multi-node `.gguf` RPC splitting requires optional `llama.enabled = true` with local `llama-server` / `rpc-server`.
- **Per-Card VRAM**: Multiple GPUs on one host are admitted individually rather than summed into one pool.
- **Windows Native Builds**: Require MSVC linker + Windows SDK libraries (or `lld-link` + SDK) and `winsw.exe` next to [`services/windows/install-lm-swarm.ps1`](services/windows/install-lm-swarm.ps1).
- **Diagnosis Run History**: Triage keeps runs in session storage, so a full reload starts a new history. The deterministic report is not written to SQLite.
- **Orchestrator Tool Policy**: Orchestrator tasks run tools in read-only Plan mode until an interactive approval channel exists. Pipeline requests cannot disable approval for mutating tools.
- **Handoff**: The target must be trusted and execution-ready. The source is demoted only after the target confirms the coordinator role; a later failure rolls the target back. There is no quorum or fencing, so a network partition can still produce two coordinators.

---

## License

MIT. See [`LICENSE`](LICENSE).
