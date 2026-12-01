# Known limitations

- `lms` CLI syntax (`load <model> --gpu max`) is version-probed; older/newer LM Studio versions may use different flags. The adapter falls back to no-GPU syntax and reports errors honestly.
- LM Studio's standard headless REST API does not expose distributed tensor/pipeline parallelism or speculative decoding. Coordinated multi-node inference requires an alternate backend adapter (llama.cpp RPC / LM Link), implemented as a separate optional module — not claimed as native LM Studio behavior.
- Aggregate parallel throughput (many independent requests) is never presented as single-request tokens/sec.
- AMD/Intel GPU temperature/utilization depends on vendor tooling; missing tools → `None` (never fabricated).
- Apple Silicon unified memory is reported as a single pool; the scheduler accounts for unified vs discrete VRAM.
- mDNS discovery is a stub in this release; UDP broadcast is the primary discovery mechanism.
- Windows compilation requires the Windows SDK (`.lib` files) or `lld-link` plus SDK libraries.

## Performance honesty
- Single-node inference: actual tokens/sec from LM Studio.
- Multi-node independent inference: aggregate tokens/sec = sum of nodes; explicitly labeled as parallel distribution, not distributed acceleration.
- Speculative decoding: reported as `native` / `remote-coordinated` / `experimental` / `unavailable`; disabled unless measured benefit exceeds network overhead.
