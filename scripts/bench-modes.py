#!/usr/bin/env python3
"""Repeatable Direct / Automatic / Swarm latency benchmark for lm-swarm.

Stdlib only. Runs chat completions against a live daemon (or a fixture URL),
measures cold and warm first-token latency (SSE), end-to-end time, 2-way
concurrent throughput, and records the node/refusal reasons the daemon returned.

Nothing here invents numbers: an unsupported mode prints SKIP with the response.
Real hardware results must come from a real GPU node; `--selftest` labels its
numbers FIXTURE and is only a harness check.
"""

from __future__ import annotations

import argparse
import json
import os
import statistics
import sys
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODES = ("direct", "automatic", "swarm")


def now() -> float:
    return time.perf_counter()


def post_stream(
    url: str,
    api_key: str,
    payload: dict,
    timeout: float,
) -> dict:
    """One streaming chat completion. Returns timings and the routing headers."""
    body = json.dumps(payload).encode()
    req = urllib.request.Request(
        url.rstrip("/") + "/v1/chat/completions",
        data=body,
        method="POST",
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {api_key}",
        },
    )
    started = now()
    first_token: float | None = None
    chunks = 0
    text: list[str] = []
    node_id = ""
    node_name = ""
    status = 0
    error_body = ""
    try:
        with urllib.request.urlopen(req, timeout=timeout) as res:
            status = res.status
            node_id = res.headers.get("x-swarm-node-id", "")
            node_name = res.headers.get("x-swarm-node-name", "")
            ctype = res.headers.get("content-type", "")
            if "text/event-stream" not in ctype:
                raw = res.read().decode("utf-8", "replace")
                return {
                    "ok": 200 <= status < 300,
                    "status": status,
                    "error": "" if 200 <= status < 300 else raw[:400],
                    "ttft_ms": None,
                    "e2e_ms": (now() - started) * 1000,
                    "chunks": 0,
                    "node_id": node_id,
                    "node_name": node_name,
                    "streamed": False,
                }
            for raw_line in res:
                line = raw_line.decode("utf-8", "replace").strip()
                if not line.startswith("data:"):
                    continue
                data = line[5:].strip()
                if data == "[DONE]":
                    break
                try:
                    event = json.loads(data)
                except json.JSONDecodeError:
                    continue
                delta = (
                    event.get("choices", [{}])[0].get("delta", {}).get("content")
                    if event.get("choices")
                    else None
                )
                if delta:
                    if first_token is None:
                        first_token = now()
                    chunks += 1
                    text.append(delta)
    except urllib.error.HTTPError as err:
        status = err.code
        error_body = err.read().decode("utf-8", "replace")
    except Exception as err:  # noqa: BLE001 - report, never fabricate
        return {
            "ok": False,
            "status": 0,
            "error": f"{type(err).__name__}: {err}",
            "ttft_ms": None,
            "e2e_ms": (now() - started) * 1000,
            "chunks": 0,
            "node_id": "",
            "node_name": "",
            "streamed": False,
        }
    ended = now()
    return {
        "ok": 200 <= status < 300,
        "status": status,
        "error": "" if 200 <= status < 300 else error_body[:400],
        "ttft_ms": None if first_token is None else (first_token - started) * 1000,
        "e2e_ms": (ended - started) * 1000,
        "chunks": chunks,
        "node_id": node_id,
        "node_name": node_name,
        "streamed": True,
        "text": "".join(text)[:120],
    }


def mode_payload(mode: str, prompt: str, max_tokens: int, args: argparse.Namespace) -> dict | None:
    if mode == "direct":
        if not args.direct_model:
            return None
        model = args.direct_model
    elif mode == "automatic":
        model = "auto"
    else:
        model = args.swarm_alias or f"swarm/{args.swarm_role}"
    return {
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
        "stream": True,
    }


def run_mode(
    base_url: str,
    api_key: str,
    mode: str,
    args: argparse.Namespace,
) -> dict:
    payload = mode_payload(mode, args.prompt, args.max_tokens, args)
    if payload is None:
        return {
            "mode": mode,
            "status": "SKIP",
            "reason": "no --direct-model supplied; direct needs an explicit model id",
        }
    first = post_stream(base_url, api_key, payload, args.timeout)
    if not first["ok"]:
        return {
            "mode": mode,
            "status": "SKIP",
            "reason": f"HTTP {first['status']}: {first['error'] or 'no body'}",
        }
    second = post_stream(base_url, api_key, payload, args.timeout)
    if not second["ok"]:
        return {
            "mode": mode,
            "status": "SKIP",
            "reason": f"warm run HTTP {second['status']}: {second['error'] or 'no body'}",
        }

    concurrent: list[dict] = []
    lock = threading.Lock()

    def one() -> None:
        result = post_stream(base_url, api_key, payload, args.timeout)
        with lock:
            concurrent.append(result)

    threads = [threading.Thread(target=one) for _ in range(max(1, args.concurrency))]
    started = now()
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    wall_s = max(now() - started, 1e-9)
    ok_concurrent = [r for r in concurrent if r["ok"]]

    return {
        "mode": mode,
        "status": "PASS",
        "model": payload["model"],
        "cold_ttft_ms": round(first["ttft_ms"], 1) if first["ttft_ms"] is not None else None,
        "warm_ttft_ms": round(second["ttft_ms"], 1) if second["ttft_ms"] is not None else None,
        "cold_e2e_ms": round(first["e2e_ms"], 1),
        "warm_e2e_ms": round(second["e2e_ms"], 1),
        "concurrency": len(concurrent),
        "concurrent_ok": len(ok_concurrent),
        "throughput_rps": round(len(ok_concurrent) / wall_s, 3),
        "served_by": {
            "node_id": second.get("node_id", ""),
            "node_name": second.get("node_name", ""),
        },
        "warm_sample": second.get("text", ""),
        "failures": [
            {"status": r["status"], "error": r["error"]} for r in concurrent if not r["ok"]
        ],
    }


# --------------------------------------------------------------------------
# Fixture server for --selftest. It streams real SSE so the timing path runs.
# --------------------------------------------------------------------------


class FixtureHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args) -> None:  # silence
        pass

    def do_POST(self) -> None:  # noqa: N802
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        length = int(self.headers.get("Content-Length", "0"))
        try:
            body = json.loads(self.rfile.read(length) or b"{}")
        except json.JSONDecodeError:
            body = {}
        model = str(body.get("model", ""))
        if model.startswith("swarm/"):
            payload = json.dumps(
                {"error": {"message": f"fixture does not implement model '{model}'"}}
            ).encode()
            self.send_response(400)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.send_header("x-swarm-node-id", "f" * 64)
        self.send_header("x-swarm-node-name", "fixture-node")
        self.end_headers()
        for part in ("Fixed ", "fixture ", "reply."):
            event = json.dumps({"choices": [{"delta": {"content": part}}]})
            self.wfile.write(f"data: {event}\n\n".encode())
            self.wfile.flush()
            time.sleep(0.02)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def selftest() -> int:
    server = ThreadingHTTPServer(("127.0.0.1", 0), FixtureHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    url = f"http://127.0.0.1:{server.server_address[1]}"
    args = argparse.Namespace(
        direct_model="fixture-model",
        swarm_alias=None,
        swarm_role="coder",
        prompt="Reply with one short sentence.",
        max_tokens=16,
        timeout=5,
        concurrency=2,
    )
    results = [run_mode(url, "fixture-key", mode, args) for mode in MODES]
    server.shutdown()
    print(json.dumps({"label": "FIXTURE", "url": url, "results": results}, indent=2))
    ok = all(r["status"] in ("PASS", "SKIP") for r in results)
    auto = next(r for r in results if r["mode"] == "automatic")
    ok = ok and auto["status"] == "PASS" and auto["concurrent_ok"] == 2
    print("SELFTEST", "PASS" if ok else "FAIL")
    return 0 if ok else 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default=os.environ.get("LM_SWARM_URL", "http://127.0.0.1:8080"))
    parser.add_argument("--api-key", default=os.environ.get("LM_SWARM_API_KEY", ""))
    parser.add_argument("--direct-model", default=os.environ.get("LM_SWARM_DIRECT_MODEL", ""))
    parser.add_argument("--swarm-role", default="coder")
    parser.add_argument("--swarm-alias", default="")
    parser.add_argument("--prompt", default="Write one sentence about deterministic routing.")
    parser.add_argument("--max-tokens", type=int, default=48)
    parser.add_argument("--timeout", type=float, default=120)
    parser.add_argument("--concurrency", type=int, default=2)
    parser.add_argument("--model-label", default="")
    parser.add_argument("--hardware", default="")
    parser.add_argument("--network", default="")
    parser.add_argument("--settings", default="")
    parser.add_argument("--json-out", default="")
    parser.add_argument("--fixture", default="", help="label results as FIXTURE (URL is informational)")
    parser.add_argument("--selftest", action="store_true")
    args = parser.parse_args()

    if args.selftest:
        return selftest()
    if not args.api_key:
        print("--api-key or LM_SWARM_API_KEY is required", file=sys.stderr)
        return 2

    results = [run_mode(args.url, args.api_key, mode, args) for mode in MODES]
    report = {
        "label": "FIXTURE" if args.fixture else "LIVE",
        "url": args.url,
        "model": args.model_label or args.direct_model or "auto",
        "hardware": args.hardware or "caller did not supply --hardware",
        "network": args.network or "caller did not supply --network",
        "settings": args.settings or "caller did not supply --settings",
        "results": results,
    }
    text = json.dumps(report, indent=2)
    print(text)
    if args.json_out:
        with open(args.json_out, "w", encoding="utf-8") as handle:
            handle.write(text + "\n")

    header = f"{'mode':<12}{'status':<7}{'cold TTFT':>10}{'warm TTFT':>11}{'cold E2E':>10}{'rps':>8}"
    print("\n" + header)
    print("-" * len(header))
    for row in results:
        if row["status"] != "PASS":
            print(f"{row['mode']:<12}{row['status']:<7}  {row.get('reason', '')}")
            continue
        print(
            f"{row['mode']:<12}{row['status']:<7}"
            f"{str(row['cold_ttft_ms']):>10}{str(row['warm_ttft_ms']):>11}"
            f"{str(row['cold_e2e_ms']):>10}{row['throughput_rps']:>8}"
        )
    passed = [r for r in results if r["status"] == "PASS"]
    if len(passed) == 1 and passed[0]["warm_ttft_ms"]:
        times = [r["warm_ttft_ms"] for r in passed if r["warm_ttft_ms"]]
        print(f"\nmedian warm TTFT: {statistics.median(times):.1f} ms")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
