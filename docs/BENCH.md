# Routing benchmark (Direct / Automatic / Swarm)

`scripts/bench-modes.py` measures the three routing modes against one running
`lm-swarm` daemon. It is stdlib only and writes no database rows.

## Console cold-load weight

Measured from `frontend/dist/index.html` at build `c5199bc` and again after the
lazy-load change. Bytes are the sum of the assets the console requests on first
paint (uncompressed / gzip -6), not chunk sizes.

| Build | Requests | Bytes | Gzip |
| --- | --- | --- | --- |
| `c5199bc` (before) | 8 | 2,789,602 | 857,939 |
| current (after) | 5 | 731,556 | 215,873 |

That is 73.8% fewer bytes (74.8% gzip). CodeMirror and xterm now load when the
editor or terminal opens; highlight.js registers only 12 languages.

## Run against a real node

```bash
LM_SWARM_API_KEY=<gateway key> \
python3 scripts/bench-modes.py \
  --url http://127.0.0.1:8080 \
  --direct-model qwen2.5-coder-7b-instruct \
  --model-label "qwen2.5-coder-7b-instruct" \
  --hardware "2x RTX 3090, 24 GB each" \
  --network "Tailscale direct, 1 GbE" \
  --settings "scheduling.profile=balanced, prefix_cache.enabled=true" \
  --json-out bench.json
```

Modes:

- `direct` — sends the explicit `--direct-model` id. Needs `--direct-model`, else
  the run prints `SKIP` with that reason.
- `automatic` — sends `"model": "auto"`, so the router picks the model and node.
- `swarm` — sends `swarm/<role>` (default `swarm/coder`) or `--swarm-alias`.

Each mode runs one cold request (first after the mode switch), one warm request,
then two concurrent requests. The script reports:

| Column | Meaning |
| --- | --- |
| `cold_ttft_ms` | stream start to first non-empty SSE delta, first request of the mode |
| `warm_ttft_ms` | same, second request, same prompt and mode |
| `cold_e2e_ms` | stream start to the last delta |
| `throughput_rps` | successful concurrent requests per wall second (`--concurrency`, default 2) |
| `served_by` | `x-swarm-node-id` / `x-swarm-node-name` from the response |
| `failures` | HTTP status and body for refused requests |

An unsupported mode (model alias rejected, no node, VRAM refusal) is printed as
`SKIP` with the exact HTTP response. The script never fills a number it did not
measure.

## Fixture self-test

```bash
python3 scripts/bench-modes.py --selftest
```

The self-test starts a tiny in-process fixture server, streams a fixed reply,
and labels every result `FIXTURE`. It checks the timing and concurrency path
only. It is not a hardware benchmark.

## What this does not prove

- Fixture numbers say nothing about GPU or model speed.
- Cold means cold within the run, not a cold process or cold model load. Note
  the daemon and model state with `--settings` when you compare runs.
- Worker loss before the first token and during streaming must be tested
  separately, on a real two-node swarm; this script does not simulate it.
