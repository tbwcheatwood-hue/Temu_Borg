# Tool calling

The daemon can run tools for a model and send the results back to that same model. Ordinary chat completions stay a proxy. A client that wants the upstream `tool_calls` field unchanged leaves `agent` unset.

## Paths

```mermaid
flowchart LR
    Client[Chat or agent request]
    Gateway[Gateway]
    Loop[Tool loop]
    Native[Native tool schema]
    Assisted[Assisted JSON prompt]
    Exec[Sandbox and MCP]
    Model[LM Studio, llama.cpp, or Ollama]

    Client --> Gateway
    Gateway -->|no agent flag| Model
    Gateway -->|agent| Loop
    Loop -->|protocol native| Native
    Loop -->|protocol assisted| Assisted
    Native --> Model
    Assisted --> Model
    Model --> Loop
    Loop --> Exec
    Exec --> Loop
```

One internal call is `{ id, name, arguments }`. OpenAI streamed fragments are joined by index before that call exists. Ollama's `/api/chat` objects are converted into the same shape. The assisted parser accepts a bare JSON object, a fenced block, or a tagged block such as `<tool_call>`, `<toolcall>`, or `<tools>`. It repairs trailing commas, single quotes, and bare keys when the result is unambiguous. `<tool>` does not match the longer tags.

## Protocols

`protocol` is `auto`, `native`, or `assisted`.

`auto` uses `tools.capability_overrides` first, then a saved result in `tool-capabilities.json`. If neither exists, the daemon sends one completion that asks for `capability_probe`. A structured tool call stores `native`. Any other reply stores `assisted`. The probe is a real completion, not a name-based guess.

`native` sends OpenAI-style `tools` (or Ollama's tool list) and reads `tool_calls`. If the server returns none, one JSON object in the text is still executed, and its result goes back as a user message. Structured calls go back as `role: tool`.

`assisted` does not send a tool schema to the server. The system prompt requires exactly one JSON object. A reply that is not a call is returned to the model with a correction, up to `tools.max_format_retries`. `{"tool":"finish","arguments":{"summary":"..."}}` ends the run.

The assisted prompt and retry follow the same idea as Kayock's Local Forge (MIT): one JSON action per turn, light JSON repair, and a corrective message. The code here is Rust written for this daemon.

## Backends

| `backend` | Where the completion goes |
| --- | --- |
| `swarm` | The scheduler's LM Studio, or llama.cpp when the model id is a `.gguf` inside `llama.model_dir` and `llama.enabled` is set |
| `ollama` | `tools.ollama_base` `/api/chat` |
| `openai` | `tools.openai_base` `/v1/chat/completions`, or a loopback `openai_base` on the request |

LM Studio, llama.cpp `llama-server`, and Ollama's `/v1` endpoint share the OpenAI client. No paid API is required.

## Tools

The agent is offered:

- `list_dir`, `read_file`, `write_file`, `edit_file` inside the workspace
- `run_command` with the workspace as the working directory
- tools discovered from configured MCP servers, named `mcp_<server>_<tool>`

`qr_generate` stays on `POST /api/tools/qr/execute` and is not offered to the agent, so a coding task cannot substitute that helper for a program.

File paths are resolved lexically and then through real paths. A symlink that leaves the workspace is rejected. Commands are refused when they contain `..` or a denylisted fragment such as `sudo` or `shutdown`. When `bwrap` exists and `tools.bubblewrap` is true, the command sees the workspace read-write and the system directories read-only. The network stays available so a local install can fetch a package. Commands run in a non-login shell. If the host resolver configuration is a symlink into `/run`, that directory is mounted read-only so name lookup works. Output and runtime are capped.

`tools.enabled_capabilities` empty means every category. Otherwise use `file`, `code`, `qr`, or `mcp`. `tools.denied_permissions` refuses `fs.read`, `fs.write`, `process.exec`, or `mcp`.

The loop stops at `max_turns`, `max_tool_calls`, or when the same name and arguments repeat `max_identical` times. Turn count uses `AgentOrchestrator`.

## MCP

```toml
[[tools.mcp]]
name = "echo"
transport = "stdio"
command = "python3"
args = ["server.py"]
```

`transport = "http"` uses `url`. The client sends `initialize`, `notifications/initialized`, `tools/list`, and `tools/call` as JSON-RPC. Stdio frames are `Content-Length`. A server that does not initialize is left unhealthy and is not called.

## Streaming

Native tool-call deltas are assembled while they arrive. The client stream emits `tool_call_delta` for each fragment, then `tool_request` and `tool_result` when the call runs. Text fragments use `text`. The event list is in `docs/API.md`.

## Config

Older configs load with the defaults: tools on, 40 turns, Ollama at `http://127.0.0.1:11434`, workspace `<data_dir>/agent-workspace`.

```toml
[tools]
workspace = "/var/lib/lm-swarm/workspace"
max_turns = 40
bubblewrap = true

[tools.capability_overrides]
"some-model" = "assisted"
```
