# API reference

Base: `http://<swarm-ip>:8080`

When `auth.enabled` is true, `/v1` accepts only `auth.gateway_api_key`. `/api/nodes`, `/api/roles`, and `/api/scheduling` accept only `auth.admin_api_key`. `/health` stays open. WebSocket `/telemetry` does not take the key in the URL. When auth is on, the first text frame must be `{"api_key":"<gateway key>"}`. A query parameter is rejected.

## GET /health

`{ status, service, endpoint, node_id, thermal }`

`thermal` is `{ cpu_temperature_c, cpu_fan_rpm, gpus: [ { index, temperature_c, fan_speed_percent } ] }` for this node. A sensor that was not read is null. CPU fan RPM is set only when a hwmon label names the CPU fan. GPU fan speed is a percent.

## GET /v1/models

`{ object: "list", data: [ { id, object, owned_by, loaded, node, local, tool_calling } ] }`

`tool_calling` is true or false after a capability probe, and null until then.

## POST /v1/chat/completions

Body: `{ model, messages[], stream?, ... }`. Unknown OpenAI fields (`tools`, images, `response_format`) are forwarded to LM Studio. Clients that execute tools themselves keep that path.

Set `"agent": true` to run the server tool loop instead of proxying. That uses the same body fields as `POST /v1/agent/completions`. A request without `agent` is not executed by the daemon.

`model` may be `swarm/<role>` after `POST /api/roles` tagged that role.

`stream: true` returns `text/event-stream`.

A model id ending in `.gguf` is served by llama.cpp only when `llama.enabled` is true, the file is inside `llama.model_dir`, and `llama-server` exists. Otherwise the request stays on LM Studio. The daemon does not invent a completion.

## POST /v1/agent/completions

Gateway key. Runs the tool loop and returns tool results to the same model.

```json
{
  "model": "qwen2.5-coder",
  "messages": [{"role": "user", "content": "create a file"}],
  "backend": "swarm",
  "protocol": "auto",
  "workspace": "job-1",
  "stream": true
}
```

`backend` is `swarm` (LM Studio or llama.cpp via the router), `ollama` (`tools.ollama_base`), or `openai` (`tools.openai_base`, or a loopback `openai_base` in the body). `protocol` is `auto`, `native`, or `assisted`. `workspace` is a relative directory inside `tools.workspace`.

`stream: false` returns `{ object: "agent.completion", protocol, turns, error, choices, tool_trace }`.

`stream: true` is `text/event-stream`. Each event is `data: {json}` and the stream ends with `data: [DONE]`. Event `type` values:

| type | meaning |
| --- | --- |
| `status` | protocol, backend, and model. `protocol: probing` is a capability check. |
| `text` | assistant text fragment |
| `tool_call_delta` | one fragment of a streamed tool call (`index`, `id`, `name`, `arguments_delta`) |
| `tool_request` | a call about to run (`status`: `running`) |
| `tool_result` | `ok` and `output` |
| `error` | loop protection, a format retry, or an upstream failure |
| `done` | final `content`, `turns`, `protocol` |

## GET /v1/ollama/models

Gateway key. Proxies Ollama `GET /api/tags`. A down Ollama is 502.

## GET /api/tools

Admin key. `{ tools: [ { id, name, description, parameters, timeout_secs, permissions, available } ] }`

## POST /api/tools

Admin key. Registers tool metadata. Built-in and MCP tools are registered by the daemon.

## POST /api/tools/{id}/execute

Admin key. Runs a built-in tool. `id` `qr` still returns `{ ok, png_base64 }`. Other tools return `{ ok, output }`.

## GET /api/tools/capabilities

Admin key. `{ capabilities: [ { model, protocol, source } ] }`. `source` is `probe`, `override`, or `config`.

## POST /api/tools/capabilities

Admin key. Body `{ "model": "<id>", "protocol": "native" | "assisted" | "auto" }`. `auto` clears a saved override. A value in `tools.capability_overrides` still wins.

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

## GET /api/scheduling

Admin key. `{ active, profiles }`. `active` is the profile the next chat uses. Each profile has `id`, `label`, `summary`, and `hardware` weights for free VRAM, whether the model fits, GPU use, CPU, and GPU temperature.

## POST /api/scheduling

Admin key. Body `{ "profile": "vram-conservation" }`. Names are `performance-first`, `lowest-latency`, `balanced`, `vram-conservation`, `model-affinity`, and `manual`. Anything else is 400. The choice is stored and restored on the next start, ahead of `scheduling.profile`.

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
