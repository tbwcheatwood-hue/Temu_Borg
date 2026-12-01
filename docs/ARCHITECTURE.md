# Architecture

## Control plane / data plane separation

The daemon is split so control-plane operations (discovery, health, telemetry, scheduling) never block active inference requests (data plane).

### Control plane responsibilities
- Node discovery (UDP broadcast beacon; mDNS stub planned)
- Node registration + identity (Ed25519, SHA-256 of public key)
- Hardware telemetry (1000ms WebSocket stream)
- Model inventory + registry
- Role management (`swarm/coder`, `swarm/architect`, …)
- Health monitoring + heartbeat + quarantine + recovery
- Resource scheduling (weighted scoring engine)
- VRAM broker (safe load/unload/swap)
- Persistent configuration (SQLite)

### Data plane responsibilities
- OpenAI-compatible API (`:8080/v1`)
- Inference routing (model-affinity, load-balanced, role aliases)
- Streaming responses (SSE proxy to node LM Studio)
- Model-affinity decisions + load balancing
- Request tracking + performance monitoring

## Node agent

Every machine runs the `lm-swarm` daemon. It:
1. Detects local LM Studio (`lms` on PATH + common install dirs).
2. Talks to local `lms` CLI (lifecycle) and `http://127.0.0.1:1234/v1` (inference).
3. Reports hardware + model inventory via telemetry.
4. Broadcasts a UDP beacon every 5s (identity, models, VRAM, listen addr).
5. Maintains a heartbeat with the swarm.
6. Accepts authenticated lifecycle commands (load/unload/prewarm).

The daemon runs without a browser, frontend, or terminal (see `services/`).

## Discovery & link awareness

- UDP beacon on a dedicated port; automatic subnet discovery.
- Optional manual peers (VLANs, Tailscale).
- Duplicate-node detection by NodeId.
- 2-second micro-ping/bandwidth probe at handshake classifies links: 10GbE / 2.5GbE / 1GbE / Wi-Fi / Other.
- Slow links are reserved for standalone parallel requests, draft models, embeddings, lightweight agent workloads — never for tensor/layer splitting.

## Scheduling

Weighted scoring over: model loaded, available VRAM, model fit, queue depth, GPU util, tokens/sec, health, latency, throughput, CPU, temperature, manual priority. Six profiles: Performance First, Lowest Latency, Balanced, VRAM Conservation, Model Affinity, Manual. Decisions logged to SQLite `routing_log` for inspection.

## VRAM broker

Before routing Model B to a node holding Model A:
1. Estimate Model B memory (weights + KV cache + context + overhead).
2. Check safety margin.
3. If Model A can be unloaded (no active requests), `lms unload` then `lms load <model> --gpu max`.
4. Verify availability; resume routing.
Never unloads a model actively serving requests without admin override.

## Reliability

- Heartbeat + configurable timeout; offline detection + auto-reconnection.
- Circuit breaker: 3 consecutive failures quarantines a node for 60s.
- Safe retry: never retry after streaming has begun.
- Graceful shutdown: stop new requests, finish active, persist state, close WS cleanly.

## Security

- Optional gateway API key + admin key.
- Pairing approval for new nodes; trusted-node lists; revocation.
- Rate limiting + request size limits (configurable).
- Optional TLS; no cloud telemetry.

## Hardware

Normalized schema for NVIDIA (nvidia-smi), AMD (rocm-smi), Intel, Apple Silicon (system_profiler). Discrete vs unified memory distinguished. Unavailable metrics are `None` — never fabricated.
