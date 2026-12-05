# API reference

Base: `http://<swarm-ip>:8080`

When `auth.enabled` is true, `/v1` accepts only `auth.gateway_api_key`. `/api/nodes`, `/api/roles`, and `/api/scheduling` accept only `auth.admin_api_key`. `/health` stays open. WebSocket `/telemetry` does not take the key in the URL. When auth is on, the first text frame must be `{"api_key":"<gateway key>"}`. A query parameter is rejected.

## GET /health

`{ status, service, endpoint, node_id, thermal }`

`thermal` is `{ cpu_temperature_c, cpu_fan_rpm, gpus: [ { index, name, temperature_c, fan_speed_percent, utilization_percent, vram_total_bytes, vram_used_bytes } ] }` for this node. Each GPU is a separate object. The fields are not summed into one memory pool. A sensor that was not read is null. CPU fan RPM is set only when a hwmon label names the CPU fan. GPU fan speed is a percent.

## GET /v1/models

`{ object: "list", data: [ { id, object, owned_by, loaded, node, local, tool_calling } ] }`

`tool_calling` is true or false after a capability probe, and null until then.

## POST /v1/chat/completions

Body: `{ model, messages[], stream?, tools?, tool_choice?, protocol?, max_tokens?, ... }`.

Three behaviors:

- No `tools`, or `tool_choice: "none"`, and no `agent`: the body is proxied. `max_tokens` is the client's value.
- `tools` is a non-empty array and `agent` is not true: the client harness translates the model reply into OpenAI `tool_calls`. The daemon does not execute those tools. Optional `protocol` is `auto` (default), `native`, or `assisted`. `stream: true` returns synthetic OpenAI chunks with `delta.tool_calls` and `finish_reason: tool_calls`.
- `"agent": true` runs the server tool loop. That uses the same body fields as `POST /v1/agent/completions`. If both `agent` and `tools` are set, the server loop wins and the client tool list is not executed.

`model` may be `swarm/<role>` after `POST /api/roles` tagged that role. `swarm/coder` and `swarm/architect` are unchanged.

`temu_borg.orchestrate: true`, or `model` `swarm/auto` / `swarm/orchestrate`, asks the orchestrator to handle that chat. `temu_borg.mode` selects `automatic`, `direct`, `swarm`, `consensus`, or `resource-saver`; otherwise the configured mode is used. A simple automatic prompt still uses the existing streaming path. `swarm/orchestrate` always runs a workflow. `swarm/auto` on a direct reply is rejected, because that alias is not a model id. `agent: true` and a client `tools` array stay on the existing paths and win over orchestration. `temu_borg` is removed before the body reaches LM Studio. A workflow reply is one assembled message, then SSE `[DONE]` when `stream` is true. It is not token-by-token streaming.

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

`mode` is `legacy` (default), `ask`, `plan`, or `agent`. `ask` and `plan` expose only `list_files`, `search_code`, `read_file`, and `list_dir`. `agent` runs the full tool belt, snapshots the workspace before the first mutation, and verifies after edits. `max_steps` defaults to 25 for `agent` and 8 for `ask` and `plan`. When `mode` is not `legacy` and `workspace` is omitted, the loop uses `ide.workspace_dir`. `diff_review: true` (also on when the orchestrator mode is `consensus`) rejects a finished diff that contains `BEGIN PRIVATE KEY` or `aws_secret_access_key`.

`stream: false` returns `{ object: "agent.completion", protocol, turns, error, choices, tool_trace }`.

`stream: true` is `text/event-stream`. Each event is `data: {json}` and the stream ends with `data: [DONE]`. Event `type` values:

| type | meaning |
| --- | --- |
| `status` | protocol, backend, and model. `protocol: probing` is a capability check. |
| `text` | assistant answer text, after the turn is classified. Tool JSON is not emitted as `text`. |
| `tool_call_delta` | one fragment of a streamed tool call (`index`, `id`, `name`, `arguments_delta`) |
| `tool_request` | a call about to run (`status`: `running`) |
| `tool_start` | the same call, with `execution_id` and `timestamp_ms` |
| `tool_result` | `ok` and `output` |
| `phase_change` | `planning`, `editing`, `verifying`, or `fixing` |
| `plan_ready` | the Plan-mode JSON object |
| `file_changed` | relative `path` and `turn_id` after a successful write, edit, or delete |
| `verify_result` | `command`, `exit_code`, `ok`, `output` |
| `checkpoint_created` | `turn_id` of the pre-edit snapshot |
| `turn_complete` | `turn_id` and final `content` for an IDE-mode run |
| `error` | loop protection, a format retry, or an upstream failure |
| `done` | final `content`, `turns`, `protocol` |

## GET /api/ide/checkpoints/{turn_id}/diff

Admin key. Loopback unless `ide.allow_remote` is true. Returns `{ turn_id, files: [ { path, added, removed, diff } ], added, removed, tree }`. `tree` is the `git write-tree` id when the IDE workspace is inside a work tree.

## POST /api/ide/checkpoints/{turn_id}/revert

Admin key. Same loopback rule. Restores every file in that turn's backup and deletes files created after the snapshot. Response: `{ ok: true, message }`.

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

`vram_*` and `link_class` are null until a real sample or probe exists. Each node also includes `hostname`, `connection_state` (`unknown`, `connecting`, `connected`, `disconnected`, `unavailable`), `availability` (`healthy`, `degraded`, `failover_active`, `temporarily_unreachable`, `unavailable`, `not_accepting_workloads`, `unknown`), `accepting_workloads`, `active_endpoint`, `link_quality`, `endpoints`, `execution_ready`, `cpu_cores`, `ram_total_bytes`, `ram_available_bytes`, `gpus`, `models`, `capabilities`, `inference_url`, `last_seen`, `last_heartbeat`, and `last_error`. `execution_ready` is true only for this node, or for a trusted peer whose last signed probe succeeded and `accepting_workloads` is true. A discovered peer is listed before it is trusted. Trust is still required before it can receive work.

## GET /api/nodes/{node_id}

Admin key. The same object as one entry of `GET /api/nodes`.

## POST /api/nodes/add

Admin key. Body `{ "address": "ip:port" }`. The gateway fetches `/api/node/identity`, checks the signature, and registers the peer through the same path as a UDP beacon. Trust is not granted.

## POST /api/nodes/{node_id}/connect

Admin key. Approves the peer when it is not already trusted, then probes it. A refused or unreachable probe is reported on `last_error` and the peer is not execution-ready.

## POST /api/nodes/{node_id}/disconnect

Admin key. Stops routing to the peer and keeps the registration. Heartbeats do not mark it connected again until reconnect.

## POST /api/nodes/{node_id}/reconnect

Admin key. Clears that hold. When a beacon has been waiting from a new address, the gateway accepts the move only after that address returns this node's signed identity.

## DELETE /api/nodes/{node_id}

Admin key. Drops the peer from memory and clears its saved trust and address. A later beacon can discover it again as `unknown`.

## POST /api/nodes/{node_id}/trust

Admin key. Body `{ "trust": "trusted" }` or `"revoked"`.

## POST /api/nodes/{node_id}/endpoints

Admin key. Body `{ "address": "ip:port" }`. Fetches `/api/node/identity` from that endpoint, verifies its Ed25519 signature matches `node_id` and passes the configured subnet filter, probes link quality, and registers it as a verified multi-path endpoint on the same logical peer.

## POST /api/nodes/{node_id}/workloads

Admin key. Body `{ "accepting_workloads": true|false }`. Marks whether a connected node accepts new routed workloads without disconnecting it.

## GET /api/network/diagnostics

Admin key. Returns `{ interfaces, discovery, arp_neighbors, peers }` with enumerated local adapters, live UDP/multicast/IPv6/mDNS diagnostics counters, read-only ARP entries (when `discovery.enable_arp_awareness = true`), and per-peer active-endpoint summaries.

## POST /api/roles

Admin key. Body `{ "role": "coder", "model": "<model id>" }`. Unknown models return 404. Chat can then use `swarm/coder`. The assignment is stored and applied again after a restart, once that model is listed. Deleting the role removes the stored assignment, so a later model refresh does not put it back.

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

## GET /orchestrator/status

Gateway key, same limiter as `/v1`. `{ enabled, mode, active_workflows, current_task, current_id, agents, consensus, gpus, circuit_breakers, multi_gpu_backend }`. `gpus` lists each card the orchestrator has observed. VRAM is per card.

## GET /orchestrator/agents

`{ agents: [planner, architect, coder, research, analyst, security, debugging, testing, documentation, judge, synthesizer, supervisor] }`

## GET /orchestrator/workflows

`{ workflows: [ { id, status, mode, prompt, consensus, error } ] }`

## POST /orchestrator/tasks

`{ prompt, mode?, model?, id?, max_tokens? }`. Returns the finished workflow: `{ id, status, mode, prompt, final_text, error, consensus, trace, nodes }`. `nodes` includes `role`, `state`, `model`, `gpu_index`, `placement`, and `verdict`.

## GET /orchestrator/tasks/{id}

The same workflow object. 404 when the id is unknown.

## POST /orchestrator/tasks/{id}/cancel

`{ id, cancel: "requested" }` while that workflow is running. Cancellation is checked between steps. A partial stream is not retried.

## GET /orchestrator/consensus/{id}

The consensus object for that workflow, or 404.

## GET /orchestrator/circuit-breakers

`{ circuit_breakers: [ { key, state, reason } ] }` for breakers that are not closed.

## GET /orchestrator/gpus

`{ gpus }` from the same observation as status. This is admission state, not a claim that LM Studio pinned the request to that index.

## GET /orchestrator/metrics

Same body as `GET /orchestrator/status`.

Connected computers stay on `GET /api/nodes`. Each node includes a `gpus` array. The older `vram_total_bytes` field is still the largest card, kept so existing clients do not break.

## Integration

```python
from openai import OpenAI
client = OpenAI(base_url="http://<swarm-ip>:8080/v1", api_key="optional-key")
r = client.chat.completions.create(model="swarm/coder", messages=[{"role":"user","content":"hi"}])
```

`swarm/coder` resolves only after a role assignment.
