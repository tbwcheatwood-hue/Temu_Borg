# Architecture

The daemon splits control-plane work (discovery, trust, scheduling, VRAM decisions, SQLite) from the inference path. Telemetry is published on a broadcast channel. A slow WebSocket subscriber is skipped and does not block a chat completion.

## Control plane

- UDP beacons on `discovery.broadcast_port` (default 9101), each signed with the node Ed25519 key. The node id is SHA-256 of the public key. The packet source is the peer address.
- Optional mDNS (`discovery.mdns`) and `discovery.manual_peers` for peers UDP cannot see. Both still require a verified beacon and do not grant trust.
- Hardware samples on `hardware.telemetry_interval_ms`, pushed to WebSocket `/telemetry`.
- Model inventory from `lms`, refreshed every 5 seconds.
- Scheduler with six profiles. Peer latency and bandwidth come from a TCP probe of the peer's gateway, run when the peer is new or its address changes.
- VRAM broker. Idle models may be unloaded. A model with in-flight requests is not unloaded, and the safety margin is enforced.
- Optional llama.cpp process for `.gguf` paths. See `docs/LIMITATIONS.md`. It does not replace LM Studio routing.

## Data plane

- `GET /v1/models`, `POST /v1/chat/completions`, `POST /v1/embeddings` on `gateway.bind_addr` (default `:8080`).
- Chat bodies are forwarded, including fields the gateway does not interpret.
- Embeddings are proxied. Vectors are never synthesized.
- Streaming is an SSE relay. A stream that has started is not retried.

## Trust

Operator approval makes a peer `trusted`. A signed check of the peer's `/api/node/trust` promotes that to `paired` when the peer also trusts us, and drops `paired` when it does not. `revoked` stays revoked.

## Frontend

Vite + React on `:5173` in development. It shows health, models, a streaming chat box, node trust and revoke, VRAM and link class, and a role assignment control. It is not a patch-bay.
