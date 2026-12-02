# Tool-calling repair

This note records why Cline and the built-in IDE behaved like ordinary chat, what changed, and what a live local model actually did.

## Root causes

1. **Cline never reached an executor.** Cline posts to `/v1/chat/completions` with its own `tools` array and runs whatever comes back in `tool_calls`. The gateway forwarded that body unchanged. Local models usually put the call in `message.content` as JSON. Cline displayed that text and did not run it. The daemon did not run it either.

2. **The IDE showed tool JSON as chat.** The built-in IDE calls `/v1/agent/completions` only when agent tools are enabled, and that checkbox started off. When it was on, the server streamed every content token as a `text` event before it knew whether the text was a tool call. The UI appended those tokens, so the JSON appeared as the assistant's answer. If the parser missed the dialect, nothing ran, and the model later invented a result.

3. **Recovery was too narrow, then too wide.** The first parser kept a single object and skipped some wrappers (`tool_calls` lists, `[tool_call]` tags). After that was widened, an assisted reply that contained several calls ran all of them before the model saw any result. A weak model then wrote the next file from its plan, including the literal text `[TOOL RESULT]`, and repeated the same failed call between other calls. The repeat check only counted a consecutive streak, so the cycle continued.

4. **A plan was treated as a finished answer.** In native mode a prose plan, with no tool call, ended the loop. Models that ignore the tool schema never got a corrective retry.

## Repairs

- **Client harness** (`daemon/src/tools/harness.rs`). A chat completion that includes client tools, and does not set `agent: true`, is translated into OpenAI `tool_calls` and is not executed. `tool_choice: "none"` stays a proxy. `agent: true` still wins, so the same request is not both executed and returned. History with `role: tool` or assistant `tool_calls` is context for the next turn. Structured calls that match the client's tool names win over a copy of the same JSON in the text. A long answer that only mentions a call stays text. `stream: true` returns synthetic OpenAI chunks (`delta.tool_calls`, `finish_reason: tool_calls`, then `[DONE]`). The daemon does not invent token usage.
- **Server loop** (`daemon/src/tools/agent.rs`). Content is buffered until the turn is classified. Answer text is one `text` event. Tool JSON is not streamed as chat. A recovered text call runs one at a time, and the real output goes back before the next decision. Structured native `tool_calls` in one message still all run. Before any tool has run, a native reply with no call is sent back. `auto` then continues as assisted. The same name and arguments stop the loop once they have occurred `tools.max_identical` times in the recent window.
- **Parsing** (`daemon/src/tools/extract.rs`). One or more calls are recovered from bare JSON, fences, tags, `[tool_call]`, and `tool_calls` lists. Identical name and argument text collapse to one call. Trailing commas, single quotes, bare keys, and smart quotes are repaired when the result is unambiguous.
- **Limits.** A client's `max_tokens` is forwarded as sent. Omitting it does not clamp the turn to `tools.max_output_tokens`. `gateway.request_timeout_secs` is unchanged. The capability probe still asks for 128 tokens.
- **Loopback check.** `openai_base` is parsed as a URL. A userinfo trick such as `http://127.0.0.1:9@evil.example` is not treated as loopback.
- **IDE.** The agent-tools checkbox starts on. The label is "agent tools". Protocol still defaults to `auto`.

Assisted calling follows the same idea as Kayock's Local Forge (MIT): one JSON action, light JSON repair, a `[TOOL RESULT]` user message, and a corrective nudge. The implementation is Rust in this repo. Kayock's workspace, plan, and memory tools were not copied.

## Live qualification

The daemon under test listened on `127.0.0.1:18080` with authentication off, discovery off, and tools on. Inference went to LM Studio on port 1234. No loaded model was unloaded. Unit tests use a mock server and are not this evidence.

A one-call smoke test with `deepseek-r1-distill-qwen-7b-spo-deepseek-v3` in assisted mode called `write_file`. The workspace file `hello.txt` contained `hello`. The chat text was the summary, not the JSON.

The QR task asked the model to create `qrgen/qrgen.py`, install what it needed inside the workspace, run it, read failures, and encode `TEMU-BORG-QR-OK` into a PNG. The verifier decodes with OpenCV. `pyzbar` could not, because `libzbar` is not installed.

| Run | What happened |
| --- | --- |
| deepseek, IDE native | Four turns. Three nudges. The model only wrote a plan. No files. |
| deepseek, IDE assisted | Real `edit_file`, `write_file`, `run_command`, and `read_file` results, including `python: command not found` and a syntax error for the file it had just written as `[TOOL RESULT]`. It then repeated the same failed calls. The loop stopped at `max_identical`. No PNG. |
| deepseek, Cline assisted | The client, not the daemon, created `qrgen/qrgen.py`, listed it, and ran `pip`. `pip` failed with the real externally-managed-environment error and a download error. The daemon workspace did not change. No PNG. |
| deepseek, Cline auto | The model returned JSON for a tool named `generator`, which the client did not advertise. Nothing ran. The daemon workspace did not change. |
| parable 3B, IDE assisted, first | The sandbox `run_command` created `.venv`, installed `qrcode` and `pillow`, and wrote `qrgen/qrgen.py`. Running `python3` then failed with `No module named qrcode` because that interpreter is not the venv. The identical-call limit stopped the cycle before it switched interpreters. The program also called `qrcode` with an API that library does not have. |
| parable 3B, IDE assisted, second | `run_command` installed `qrcode[pil]` in `.venv`. `write_file` wrote a 476-byte `qrgen/qrgen.py` that uses `qrcode.QRCode` and `add_data`. The model then finished and claimed `qrgen/out.png` existed. It did not. No `run_command` had executed the script. |
| parable 3B, Cline assisted | The client ran `python3 -m venv` inside `qrgen/`. `ensurepip` failed and the model repeated that command until the turn cap. It wrote no program. The daemon workspace did not change. |

After the second parable IDE run stopped, the operator ran the file the agent had written:

```text
.venv/bin/python qrgen/qrgen.py TEMU-BORG-QR-OK qrgen/out.png
```

OpenCV decoded that PNG as `TEMU-BORG-QR-OK`. That run was not a tool result the model received. The agent did not build and test the program by itself, and it reported a check that had not happened.

So the execution path is real: files are created, commands run in the workspace sandbox, and the model is given the command's stdout and exit code. Neither loaded model carried the QR task through to a PNG on its own. `qwen2.5-coder-14b` is installed in LM Studio and was not loaded. Loading it would need free VRAM that the two resident models already occupy.

## Follow-up

A later pass rejects a `finish` summary that names a missing path or claims a command that never succeeded, counts only failed repeats, sets `TMPDIR` inside the workspace, keeps the IDE conversation, and retries a client tool name that was not advertised. The MCP echo fixture is called from the agent loop in `agent_calls_an_mcp_echo_tool`.

A repeat of the parable IDE run wrote `qrgen/qrgen.py` and then finished by claiming `.venv/bin/python` and `qrgen/out.png`. The daemon sent that claim back three times. The model listed the directory instead of creating the venv or running the script, and after the retry budget the summary was accepted. No PNG was produced. The check works. This model still stops telling the truth before it runs the program.

## Remaining limits

- After `tools.max_format_retries`, a finish summary is accepted even if it still names missing files.
- Native mode cannot force a model that only writes prose to emit `tool_calls`. After the retries, the plan is the answer.
- The repeat limit stops a model that retries one command instead of changing it. The default remains 3. The live re-run that installed `qrcode[pil]` used 8 in the qualification config only.
- Bubblewrap, when present, runs commands with the workspace as `/work` and a tmpfs `/tmp`. System `pip` on this host is PEP 668 externally managed. A venv inside the workspace works. The command denylist rejects `..` anywhere in the command text.
- Client tools and server tools are different names (`write_to_file` versus `write_file`). The daemon does not execute the client's list.
- MCP is unchanged: a server that does not initialize is not called. This qualification did not configure an MCP server.
- The IDE sends only the current prompt, not earlier chat turns.

## Useful next steps

- Reject a `finish` summary that names an output the last tool result does not support, and ask the model to check.
- Count only failing repeats toward `max_identical`, so a successful install can be followed by a changed command.
- Give the command tool a `python3` that can see a workspace venv, or surface "use `.venv/bin/python`" in the externally-managed pip error.
- Qualify again with a coder model once there is room to load it without unloading the models already in memory.
- Teach the IDE to keep the conversation, so a later message can continue a workspace the agent already changed.
