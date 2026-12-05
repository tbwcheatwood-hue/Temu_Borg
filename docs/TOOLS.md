# Tool calling

The repair notes, live qualification, and remaining limits are in `docs/TOOL_CALLING.md`.

The daemon has two tool paths. They do not run the same call twice.

- **Server agent.** `POST /v1/agent/completions`, or `POST /v1/chat/completions` with `"agent": true`, executes the daemon's tools (`list_files`, `search_code`, `list_dir`, `read_file`, `write_file`, `edit_file`, `delete_file`, `run_command`, and configured MCP tools) and sends the real output back to the model. The built-in IDE uses this path when "agent tools" is on. `mode` is `ask`, `plan`, `agent`, or omitted `legacy`.
- **Client harness.** `POST /v1/chat/completions` with a non-empty `tools` array and without `agent: true` is for clients that execute tools themselves, including Cline. The daemon translates the model reply into OpenAI `tool_calls` and does not run them. `tool_choice: "none"` and an empty `tools` array stay a plain proxy.

## Paths

```mermaid
flowchart LR
    Client[Chat or agent request]
    Gateway[Gateway]
    Harness[Client tool harness]
    Loop[Server tool loop]
    Model[LM Studio, llama.cpp, or Ollama]
    Exec[Sandbox and MCP]

    Client --> Gateway
    Gateway -->|client tools| Harness
    Gateway -->|agent| Loop
    Gateway -->|plain chat| Model
    Harness --> Model
    Loop --> Model
    Model --> Harness
    Model --> Loop
    Loop --> Exec
    Exec --> Loop
    Harness -->|tool_calls, not executed| Client
```

One internal call is `{ id, name, arguments }`. OpenAI streamed fragments are joined by index before that call exists. Ollama's `/api/chat` objects are converted into the same shape. The parser strips `<think>...</think>` before it looks for a call. It accepts a bare JSON object, a fenced block, a `tool_calls` list, or a tagged block such as `<tool_call>`, `<toolcall>`, `<tools>`, or `[tool_call]`. It repairs trailing commas, single quotes, bare keys, and smart quotes when the result is unambiguous. A block that still will not parse is returned to the model as a failed tool result. `<tool>` does not match the longer tags. Identical name and argument text is kept once.

A client-tool reply that already has structured `tool_calls` for the client's tools is returned as those calls. Text is consulted only when it names one of those tools and the reply is the call, or it is wrapped in a fence or tag. A long answer that merely mentions a call stays chat text. History messages with `role: tool` or assistant `tool_calls` are context for the next turn and are not executed again.

## Protocols

`protocol` is `auto`, `native`, or `assisted`.

`auto` uses `tools.capability_overrides` first, then a saved result in `tool-capabilities.json`. On the server-agent path, if neither exists, the daemon sends one completion that asks for `capability_probe`. A structured tool call stores `native`. Any other reply stores `assisted`. The probe is a real completion, not a name-based guess. The client harness does not add that extra probe: the first request is the observation, and a protocol is stored only when a call was actually produced.

`native` sends OpenAI-style `tools` (or Ollama's tool list) and reads `tool_calls`. If the server returns none, JSON calls recovered from the text are still used. On the server-agent path those calls run, and a text-recovered result goes back as a `[TOOL RESULT]` user message. Structured calls go back as `role: tool`. On the client path the same calls are returned as `tool_calls` and are not run.

`assisted` does not send a tool schema to the server. The system prompt requires exactly one JSON object. A reply that is not a call is returned to the model with a correction, up to `tools.max_format_retries`. `{"tool":"finish","arguments":{"summary":"..."}}` ends the server-agent run only when the summary does not name a missing workspace path and does not claim a command succeeded without a successful `run_command`. A summary that overclaims is sent back as an error, up to `tools.max_format_retries`. If one reply contains several calls, the server runs the first and returns that result before the next decision. A repeated call counts toward `tools.max_identical` only after it fails. The second failure includes a short hint, such as using `.venv/bin/python` when the system interpreter cannot see a workspace virtualenv. Structured native `tool_calls` in one message all run, because that is how the client asked for them. If the upstream rejects the tool schema, `auto` retries that turn as assisted. A native reply with no call, before any tool has run, is sent back for another try. `auto` then continues in assisted mode. The same name and arguments stop the loop once they have occurred `tools.max_identical` times in the recent window, including when other calls sit between them.

The assisted prompt and retry follow the same idea as Kayock's Local Forge (MIT): one JSON action per turn, light JSON repair, and a corrective message. The code here is Rust written for this daemon. It does not copy Kayock's workspace, plan, or memory tools.

`max_tokens` on the request is forwarded as the client sent it. Omitting it does not clamp the turn to `tools.max_output_tokens`. The capability probe still asks for a short reply. `gateway.request_timeout_secs` is unchanged.

## Backends

| `backend` | Where the completion goes |
| --- | --- |
| `swarm` | The scheduler's LM Studio, or llama.cpp when the model id is a `.gguf` inside `llama.model_dir` and `llama.enabled` is set |
| `ollama` | `tools.ollama_base` `/api/chat` |
| `openai` | `tools.openai_base` `/v1/chat/completions`, or a loopback `openai_base` on the request |

LM Studio, llama.cpp `llama-server`, and Ollama's `/v1` endpoint share the OpenAI client. No paid API is required.

## Tools

The agent is offered:

- `list_files` and `search_code`, capped, skipping `.git/`, `node_modules/`, `target/`, and gitignored paths
- `list_dir` and `read_file` (a window of at most 250 lines, with the file's total line count)
- `write_file`, `edit_file` (exact block, then a whitespace-normalized match), and `delete_file`
- `run_command` in the workspace, default 60s, JSON `{ exit_code, timed_out, stdout_tail, stderr_tail }`
- tools discovered from configured MCP servers, named `mcp_<server>_<tool>`

`ask` and `plan` only receive the read-only names. `agent` may edit. The first successful edit in an agent turn writes `.temu_borg/checkpoints/<turn_id>/`. A repeated failing call with the same arguments stops that turn. After the model finishes a turn that changed files, the daemon runs `cargo check --offline`, `npm run build`, `npx tsc --noEmit`, or `pytest -q` when that project file is present, and asks for a fix up to three times.

A repo map of paths and top-level Rust, TypeScript, and Python symbols is inserted into the system prompt (about 2 KB) and updated after `write_file`, `edit_file`, and `delete_file`. Tool results older than the last four to six turns are shortened to one line.

`qr_generate` is offered to the interactive agent, in Direct mode and in orchestrated roles that run tools. It writes `qr-<hex>.png` in the workspace and returns `verified png` only after the file decodes as a PNG. The operator route `POST /api/tools/qr/execute` is the same tool. A task whose class requires a QR is not complete until that verification exists.

File paths are resolved lexically and then through real paths. A symlink that leaves the workspace is rejected. Commands are refused when they contain `..` or a denylisted fragment such as `sudo` or `shutdown`. When `bwrap` exists and `tools.bubblewrap` is true, the command sees the workspace read-write and the system directories read-only. `/dev` is not mounted. If `bwrap` is missing, the command is refused unless `tools.allow_host_shell` is true. The operator API refuses moderate, high-risk, and destructive tools. The network stays available so a local install can fetch a package. Commands run in a non-login shell. If the host resolver configuration is a symlink into `/run`, that directory is mounted read-only so name lookup works. Output and runtime are capped.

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

Native tool-call deltas are assembled while they arrive. The server-agent stream emits `tool_call_delta` for each fragment, then `tool_request` and `tool_result` when the call runs. Answer text is one `text` event after the turn is classified. Tool JSON is not streamed as chat text. The event list is in `docs/API.md`.

A client-tool request with `stream: true` returns OpenAI chunks: `delta.tool_calls` (name, then arguments), `finish_reason: tool_calls`, and `data: [DONE]`. The assistant content is null when calls were produced. The daemon does not invent `usage` counts.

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
