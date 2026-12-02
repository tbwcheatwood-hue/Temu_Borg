# Agenic Orchestrator integration

Temu Borg remains the application. Agenic Orchestrator was read as a reference and reimplemented in the Rust daemon. The Python service, its second OpenAI port, Redis, Tailscale manager, and dashboard were not imported.

## Source to destination

| Agenic capability | Temu Borg |
|---|---|
| Inference router | Existing `data/routing` and gateway. The orchestrator selects a model, then calls that router. |
| GPU scheduler | `orchestrator/gpu.rs`, plus the existing VRAM broker for load and unload. |
| Remote nodes | Existing swarm control and `GET /api/nodes`. No second discovery loop. |
| Model inventory | Existing `ModelRegistry`, read by the gateway catalog. |
| DAG execution | `orchestrator/plan.rs` and `orchestrator/engine.rs`. |
| Judge consensus | `orchestrator/consensus.rs`. |
| Circuit breakers | `orchestrator/breaker.rs`. Updated on the execution path, not by a background monitor. |
| Agent execution | `Completer` calls the existing proxy. There is no second agent runtime. |
| MCP and tools | Existing tool registry and MCP client. Tools now carry a safety class. The unattended workflow does not invoke them. |
| Hardware telemetry | Existing probe loop. NVIDIA rows also keep UUID, power, and driver when `nvidia-smi` prints them. |
| Benchmark leaderboard | Not ported. The daemon does not invent tokens/sec. |
| Workflow state | In-memory map plus the existing SQLite `workflows` table. |
| Checkpoint and resume | `Store::save_workflow` / `load_workflow`. Completed nodes are skipped. |
| Prewarming | Not ported as a one-token ping. Affinity keeps a model on the card that already holds it. |

## Status

Implemented and covered by `cargo test` in `daemon`:

- Task classification, role graph, parallel waves, cancellation, checkpoint resume.
- Per-GPU fit, thermal hysteresis, affinity, and explicit multi-GPU reservation only when configured.
- Model selection and visited-set failover.
- Judge parse, quorum, security veto, one reassessment.
- Token, turn, repetition, depth, and retry limits. Half-open recovery.
- Gateway routes under `/orchestrator/*` on the existing key and rate limit.
- Console mode control, per-GPU VRAM and utilization, consensus line, and breaker chip.

Partial:

- GPU placement is admission control. LM Studio still chooses the device.
- Orchestrated HTTP replies are one assembled body. Simple automatic chats still stream.
- Interactive agent tools remain on Direct mode. Safety classes do not yet block that loop.
- `GET /orchestrator/nodes` was not added. Use `GET /api/nodes`, which now includes a per-GPU `gpus` array.

Not implemented:

- Agenic's prewarm ping, benchmark leaderboard, Redis, Tailscale manager, and Python dashboard.
- A measured dual-RTX 3050 throughput comparison. Scheduler tests use mock cards.
- Semantic memory and a graphical workflow editor.

## Security items from the Agenic audit

These were not copied in.

1. Teredo and 6to4 origins are rejected for the telemetry socket, along with public hosts and IPv4-mapped addresses. A missing Origin is allowed so local clients still connect. Loopback, RFC1918, and IPv6 unique-local stay allowed.
2. Breakers have no background task that can race the execution path.
3. Template rendering is one pass. `__proto__`, `constructor`, and `prototype` are skipped, and inserted values have their braces escaped.
4. `schema.sql` sets SQLite `busy_timeout` to 5 seconds on open.
5. Failover keeps a visited set and does not recurse.
6. A GPU with unknown total VRAM is not treated as free capacity.
7. Pairing still uses the existing signed trust store. No new replayable worker token was added.
8. Gateway keys stay on the existing hashed constant-time compare.
9. The telemetry upgrade checks Origin before the socket is accepted.
10. Agent turns, tokens, depth, and timeouts are bounded.
11. GPU observation runs on the existing hardware loop. There is no second telemetry init task.
12. Orchestrator settings come from the same config load as the rest of the daemon.

## Tests

`cargo test --offline --lib --tests` in `daemon` passed: 151 library tests, the QR integration test, and the smaller integration binaries. The checkpoint test writes under `daemon/target/orch-test` because `/tmp` on this machine is a full tmpfs. No live dual-GPU run was part of that suite.
