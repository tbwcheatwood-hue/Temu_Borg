# Known limitations

- `lms` load flags are probed against the installed LM Studio. Unsupported flags fall back, and the error from `lms` is returned as-is.
- Several machines running LM Studio serve independent requests in parallel. That is not one request split across GPUs.
- llama.cpp is a separate, optional backend (`llama.enabled`). It is not LM Studio.
  - Speculative decoding stays `unavailable` until a draft GGUF exists and a measured tokens/sec benefit from real completions is positive. The daemon does not invent that measurement, and it does not coordinate a remote draft model.
  - RPC offload is used only for a `.gguf` path, when `llama-server` and `rpc-server` exist, and only `--rpc` addresses of peers this operator trusts who advertised a real `rpc_port`. Unknown and revoked peers are left out.
  - If the binary is missing, the file is outside `llama.model_dir`, or the file does not exist, the request stays on LM Studio. No completion is synthesized. `rpc-server`, when started, listens on `127.0.0.1` only.
- Aggregate parallel throughput is not reported as single-request tokens/sec. Telemetry leaves `inference` absent until a real measurement exists.
- Tool calls run on this machine, inside `tools.workspace`. They are not forwarded to a peer. Bubblewrap is used for commands when `bwrap` is installed; without it, commands still have a timeout, an output cap, and a denylist, but they can read host files. The denylist is not a full shell parser. Repeating one call stops at `max_identical`. Two different commands that alternate continue until `max_turns`.
- Some local servers return a tool call as text, or fail the request when the model output misses a constrained grammar. Native mode sends the tool schema and, when `tool_calls` is empty, executes one recovered text call. That recovery is not the same as a server-emitted `tool_calls` array.
- A capability probe is one real completion. It is skipped when `protocol` is `native` or `assisted`, and when `tools.capability_overrides` names the model. A probe that errors is not cached.
- Assisted mode expects one JSON object per reply. A model that ignores that after the retry limit stops with its last text.
- MCP stdio servers are started with the daemon and stopped when it exits. A server that fails to initialize is marked unhealthy and its tools are not offered. HTTP MCP is JSON-RPC POST, including an SSE body that contains one JSON-RPC message.
- `POST /v1/chat/completions` does not execute tools unless the body sets `agent` to true. Clients that want the raw `tool_calls` field still get the upstream response.
- CPU fan RPM is reported only when a hwmon label names the CPU fan. NVIDIA fan speed is a percent of the card's intended speed, not RPM. AMD and Intel temperature and utilization depend on vendor tools. Missing readings stay unset.
- Apple Silicon memory is one pool when the probe reports unified memory.
- mDNS TXT beacons that do not fit are not published. Peers can still be reached with `manual_peers` or UDP.
- A trusted peer stays at the address stored when it was approved. A beacon from a new address waits until the operator accepts that move. Beacons signed before `inference_port` existed still verify, and the inference port is 1234.
- A Windows build needs the Windows SDK, or `lld-link` plus the SDK libraries, and WinSW next to `services/windows/install-lm-swarm.ps1`. This repo is not cross-compiled from Linux.
