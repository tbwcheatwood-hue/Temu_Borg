# API reference

Base: `http://<swarm-ip>:8080`

When `auth.enabled` is true, `/v1` accepts only `auth.gateway_api_key`. `/api/nodes` and `/api/roles` accept only `auth.admin_api_key`. `/health` stays open. WebSocket `/telemetry` does not take the key in the URL. When auth is on, the first text frame must be `{"api_key":"<gateway key>"}`. A query parameter is rejected.

## GET /health

`{ status, service, endpoint, node_id }`

## GET /v1/models

`{ object: "list", data: [ { id, object, owned_by, loaded, node, local } ] }`

## POST /v1/chat/completions

Body: `{ model, messages[], stream?, ... }`. Unknown OpenAI fields (`tools`, images, `response_format`) are forwarded to LM Studio. The daemon does not claim tool calling or vision support.

`model` may be `swarm/<role>` after `POST /api/roles` tagged that role.

`stream: true` returns `text/event-stream`.

A model id ending in `.gguf` is served by llama.cpp only when `llama.enabled` is true, the file is inside `llama.model_dir`, and `llama-server` exists. Otherwise the request stays on LM Studio. The daemon does not invent a completion.

## POST /v1/embeddings

Same API key and `swarm/<role>` resolution as chat. The body is proxied to the selected node's `POST /v1/embeddings` and the upstream JSON is returned. A failed upstream call is a gateway error. The daemon does not synthesize vectors.

## GET /api/nodes

Admin key. `{ nodes: [ { node_id, name, address, api_port, trust, online, healthy, vram_total_bytes, vram_used_bytes, link_class, rpc_port } ] }`

`vram_*` and `link_class` are null until a real sample or probe exists.

## POST /api/nodes/{node_id}/trust

Admin key. Body `{ "trust": "trusted" }` or `"revoked"`.

## POST /api/roles

Admin key. Body `{ "role": "coder", "model": "<model id>" }`. Unknown models return 404. Chat can then use `swarm/coder`.

## DELETE /api/roles/{role}

Admin key. Clears that role.

## WebSocket /telemetry

Text frames about once per `hardware.telemetry_interval_ms`:

`{ node_id, timestamp, hardware, link?, inference? }`

`inference` is omitted until a real tokens/sec measurement exists. A slow subscriber is skipped and does not stall chat.

## GET /api/node/identity

Unauthenticated signed beacon, same payload UDP uses. Manual peers and mDNS fetch this. The signature is the check. The caller uses the address it connected to, not a field inside the beacon.

## POST /api/node/probe

Unauthenticated byte sink used by the link probe. The body is capped at 1 MiB and each client address is limited to 2 requests per second. A larger body is 413. Excess requests are 429. Responds `{ "bytes": n }`. The body is not echoed.

## GET /api/node/trust

Signed node request. `{ "trusts_caller": true }` when this node trusts the caller. Callers that are not trusted receive 403. Discovery never sets `paired`; a background check promotes Trusted to Paired only after both sides trust each other, and drops Paired back to Trusted when the other side stops.

## GET /api/node/status

## GET /api/node/models

## POST /api/node/models/load

## POST /api/node/models/unload

Signed node requests from a node this operator trusts. Load and unload go through the VRAM broker. A model that is serving is not unloaded.

## Integration

```python
from openai import OpenAI
client = OpenAI(base_url="http://<swarm-ip>:8080/v1", api_key="optional-key")
r = client.chat.completions.create(model="swarm/coder", messages=[{"role":"user","content":"hi"}])
```

`swarm/coder` resolves only after a role assignment.
