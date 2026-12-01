# Known limitations

- `lms` load flags are probed against the installed LM Studio. Unsupported flags fall back, and the error from `lms` is returned as-is.
- Several machines running LM Studio serve independent requests in parallel. That is not one request split across GPUs.
- llama.cpp is a separate, optional backend (`llama.enabled`). It is not LM Studio.
  - Speculative decoding stays `unavailable` until a draft GGUF exists and a measured tokens/sec benefit from real completions is positive. The daemon does not invent that measurement, and it does not coordinate a remote draft model.
  - RPC offload is used only for a `.gguf` path, when `llama-server` and `rpc-server` exist, and only `--rpc` addresses of peers this operator trusts who advertised a real `rpc_port`. Unknown and revoked peers are left out.
  - If the binary is missing, the file is outside `llama.model_dir`, or the file does not exist, the request stays on LM Studio. No completion is synthesized. `rpc-server`, when started, listens on `127.0.0.1` only.
- Aggregate parallel throughput is not reported as single-request tokens/sec. Telemetry leaves `inference` absent until a real measurement exists.
- CPU fan RPM is reported only when a hwmon label names the CPU fan. NVIDIA fan speed is a percent of the card's intended speed, not RPM. AMD and Intel temperature and utilization depend on vendor tools. Missing readings stay unset.
- Apple Silicon memory is one pool when the probe reports unified memory.
- mDNS TXT beacons that do not fit are not published. Peers can still be reached with `manual_peers` or UDP.
- A trusted peer stays at the address stored when it was approved. A beacon from a new address waits until the operator accepts that move. Beacons signed before `inference_port` existed still verify, and the inference port is 1234.
- A Windows build needs the Windows SDK, or `lld-link` plus the SDK libraries, and WinSW next to `services/windows/install-lm-swarm.ps1`. This repo is not cross-compiled from Linux.
