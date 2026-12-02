# AGENTS.md

This is the LM Studio Native LAN AI Swarm & Node Orchestrator.

## Repo layout

- `daemon/` — Rust node daemon + gateway (workspace member `lm-swarm-daemon`).
- `frontend/` — Vite + React + Tailwind UI.
- `services/` — Linux systemd, Windows PowerShell, macOS launchd installers.
- `docs/` — architecture, config, API reference.

## Key Rust files

- `daemon/src/lib.rs` — daemon assembly, subsystem wiring, graceful shutdown.
- `daemon/src/config.rs` — TOML config + validation.
- `daemon/src/identity.rs` — Ed25519 node identity, trust state, gateway auth.
- `daemon/src/store.rs` — SQLite persistence.
- `daemon/src/registry.rs` — model registry + role selection.
- `daemon/src/lms/` — LM Studio CLI + REST adapter (real + mock).
- `daemon/src/discovery/` — UDP beacons, optional mDNS, manual peers.
- `daemon/src/link/` — link latency and bandwidth probe.
- `daemon/src/hardware/` — normalized hardware schema and adapters.
- `daemon/src/control/` — swarm control, scheduler, VRAM broker.
- `daemon/src/data/` — gateway, router, streaming proxy, rate limit, agent HTTP entry.
- `daemon/src/tools/` — unified tool calls, native and assisted loops, sandbox, streaming assembly.
- `daemon/src/mcp/` — MCP catalog and stdio/HTTP client.
- `daemon/src/telemetry.rs` — WebSocket fan-out. Publishing does not block inference.
- `daemon/src/llama.rs` — optional llama.cpp server and RPC planning. Off unless configured, and never claimed as LM Studio.
- `daemon/src/orchestrator/` — task planning, DAG execution, per-GPU admission, judge consensus, and circuit breakers. It calls the existing gateway router. It does not discover peers or open a second port.

## Non-negotiable constraints

1. No placeholder implementations for core functionality.
2. Never claim a feature works when only mocked/planned.
3. Never blindly unload an actively serving model.
4. Never exceed VRAM safety margins.
5. Discovery ≠ authentication.
6. No unrestricted remote shell execution.
7. No mandatory cloud connectivity.
8. Telemetry/UI never block inference.
9. Parallel request distribution ≠ distributed inference acceleration.
10. Never fabricate hardware/performance metrics.

## Build & test

```bash
cargo build --release
cargo test
```

Windows: requires MSVC linker + Windows SDK `.lib` files, or `lld-link` + SDK.
