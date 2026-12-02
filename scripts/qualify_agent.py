#!/usr/bin/env python3
"""Live qualification of server-agent and Cline-style tool calling.

Requires a running lm-swarm and a local model the daemon can reach.
Mocked inference is not accepted. Each scenario gets an empty workspace.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

TASK = """Build a working QR code generator in this empty workspace.

Do the work with tools. A tool has not run unless its result is in the conversation.

Requirements:
1. Create the directory qrgen and the program qrgen/qrgen.py.
2. The program takes two arguments: the text to encode, and the PNG output path.
3. This machine rejects system-wide pip. Create .venv with python3 -m venv .venv, then install with .venv/bin/pip. Do not use ".." in commands.
4. After writing the program, read it back and fix anything wrong.
5. Run it so it encodes exactly this text: TEMU-BORG-QR-OK
6. Write the PNG to qrgen/out.png.
7. If a command fails, read the program, repair it, and run it again. After installing into .venv, run .venv/bin/python rather than python3.
8. Stop when qrgen/out.png exists.
"""

CLINE_TOOLS = [
    {
        "type": "function",
        "function": {
            "name": "list_files",
            "description": "List files in a workspace directory.",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
        },
    },
    {
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a workspace file.",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
        },
    },
    {
        "type": "function",
        "function": {
            "name": "write_to_file",
            "description": "Create or replace a workspace file.",
            "parameters": {
                "type": "object",
                "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
                "required": ["path", "content"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "replace_in_file",
            "description": "Replace one unique snippet in a workspace file.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old": {"type": "string"},
                    "new": {"type": "string"},
                },
                "required": ["path", "old", "new"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "execute_command",
            "description": "Run a shell command with the workspace as the working directory.",
            "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]},
        },
    },
    {
        "type": "function",
        "function": {
            "name": "attempt_completion",
            "description": "Finish the task.",
            "parameters": {"type": "object", "properties": {"result": {"type": "string"}}, "required": ["result"]},
        },
    },
]


def post_json(url, body, timeout):
    data = json.dumps(body).encode()
    req = urllib.request.Request(url, data=data, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        raw = resp.read()
        ctype = resp.headers.get("Content-Type", "")
        return resp.status, ctype, raw


def post_stream(url, body, timeout):
    data = json.dumps(body).encode()
    req = urllib.request.Request(url, data=data, headers={"Content-Type": "application/json", "Accept": "text/event-stream"})
    resp = urllib.request.urlopen(req, timeout=timeout)
    return resp


def parse_sse(raw):
    events = []
    for block in raw.decode("utf-8", "replace").split("\n\n"):
        for line in block.splitlines():
            if not line.startswith("data:"):
                continue
            data = line[5:].strip()
            if not data or data == "[DONE]":
                continue
            try:
                events.append(json.loads(data))
            except json.JSONDecodeError:
                events.append({"raw": data})
    return events


def safe_path(root: Path, user_path: str) -> Path:
    if ".." in user_path.replace("\\", "/").split("/"):
        raise ValueError("path escapes the workspace")
    path = (root / user_path.lstrip("/")).resolve()
    if root.resolve() != path and root.resolve() not in path.parents:
        raise ValueError("path escapes the workspace")
    return path


def execute_cline(root: Path, name, arguments):
    try:
        if name == "list_files":
            path = safe_path(root, arguments.get("path") or ".")
            if not path.exists():
                return False, f"no such directory: {arguments.get('path')}"
            names = sorted(p.name + ("/" if p.is_dir() else "") for p in path.iterdir())
            return True, "\n".join(names) or "(empty)"
        if name == "read_file":
            path = safe_path(root, arguments["path"])
            return True, path.read_text(errors="replace")[:20000]
        if name == "write_to_file":
            path = safe_path(root, arguments["path"])
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(arguments.get("content") or "")
            return True, f"wrote {arguments['path']} ({len(arguments.get('content') or '')} bytes)"
        if name == "replace_in_file":
            path = safe_path(root, arguments["path"])
            current = path.read_text(errors="replace")
            old = arguments.get("old") or ""
            if not old or current.count(old) != 1:
                return False, "old text was not a unique match"
            path.write_text(current.replace(old, arguments.get("new") or "", 1))
            return True, f"edited {arguments['path']}"
        if name == "execute_command":
            command = arguments.get("command") or ""
            if ".." in command:
                return False, "command rejected because it contains '..'"
            tmp = root / ".tmp"
            tmp.mkdir(exist_ok=True)
            proc = subprocess.run(
                ["/bin/bash", "-lc", command],
                cwd=root,
                capture_output=True,
                text=True,
                timeout=180,
                env={**os.environ, "HOME": str(root), "TMPDIR": str(tmp), "PYTHONUNBUFFERED": "1"},
            )
            text = (proc.stdout or "") + (proc.stderr or "")
            if proc.returncode == 0:
                return True, text or f"exit {proc.returncode}"
            return False, f"exit {proc.returncode}\n{text}"
        if name == "attempt_completion":
            return True, arguments.get("result") or "finished"
        return False, f"unknown tool {name}"
    except Exception as exc:
        return False, str(exc)


def assemble_tool_calls(events):
    slots = {}
    content = []
    for event in events:
        choice = (event.get("choices") or [{}])[0]
        delta = choice.get("delta") or {}
        if isinstance(delta.get("content"), str):
            content.append(delta["content"])
        message = choice.get("message") or {}
        calls = delta.get("tool_calls") or message.get("tool_calls") or []
        for call in calls:
            index = call.get("index", 0)
            slot = slots.setdefault(index, {"id": "", "name": "", "arguments": ""})
            if call.get("id"):
                slot["id"] = call["id"]
            fn = call.get("function") or {}
            if fn.get("name"):
                slot["name"] = fn["name"]
            args = fn.get("arguments")
            if isinstance(args, str):
                slot["arguments"] += args
            elif isinstance(args, dict):
                slot["arguments"] = json.dumps(args)
        if message.get("content"):
            content.append(message["content"])
    return "".join(content), [slots[i] for i in sorted(slots)]


def cline_run(base, model, protocol, root: Path, max_tokens, timeout):
    messages = [{"role": "user", "content": TASK}]
    trace = []
    content = ""
    for turn in range(24):
        body = {
            "model": model,
            "messages": messages,
            "tools": CLINE_TOOLS,
            "stream": True,
            "temperature": 0,
            "max_tokens": max_tokens,
        }
        if protocol:
            body["protocol"] = protocol
        status, _ctype, raw = post_json(base + "/v1/chat/completions", body, timeout)
        events = parse_sse(raw) if b"data:" in raw else [json.loads(raw.decode())]
        text, calls = assemble_tool_calls(events)
        if not calls and raw[:1] == b"{":
            payload = json.loads(raw.decode())
            text, calls = assemble_tool_calls([payload])
        content = text
        if not calls:
            trace.append({"turn": turn, "content": text[:500], "calls": []})
            break
        assistant_calls = []
        results = []
        for index, call in enumerate(calls):
            try:
                arguments = json.loads(call["arguments"] or "{}")
            except json.JSONDecodeError:
                arguments = {}
            ok, output = execute_cline(root, call["name"], arguments)
            call_id = call["id"] or f"call_{turn}_{index}"
            call["id"] = call_id
            trace.append({"turn": turn, "name": call["name"], "arguments": arguments, "ok": ok, "output": output[:1000]})
            print(f"  cline {call['name']} ok={ok} {output[:180].replace(chr(10), ' ')}", flush=True)
            assistant_calls.append({
                "id": call_id,
                "type": "function",
                "function": {"name": call["name"], "arguments": call["arguments"] or "{}"},
            })
            results.append((call_id, arguments, output))
        messages.append({"role": "assistant", "content": None, "tool_calls": assistant_calls})
        for call_id, arguments, output in results:
            messages.append({"role": "tool", "tool_call_id": call_id, "content": output[:8000]})
        if any(call["name"] == "attempt_completion" for call in calls):
            done = next(call for call in calls if call["name"] == "attempt_completion")
            try:
                done_args = json.loads(done["arguments"] or "{}")
            except json.JSONDecodeError:
                done_args = {}
            return {"trace": trace, "content": done_args.get("result", ""), "http": status}
    return {"trace": trace, "content": content, "http": 200}


def ide_run(base, model, protocol, workspace, max_tokens, timeout):
    body = {
        "model": model,
        "messages": [{"role": "user", "content": TASK}],
        "backend": "swarm",
        "protocol": protocol,
        "workspace": workspace,
        "stream": True,
        "temperature": 0,
        "max_tokens": max_tokens,
    }
    resp = post_stream(base + "/v1/agent/completions", body, timeout)
    events = []
    buf = b""
    while True:
        chunk = resp.read(4096)
        if not chunk:
            break
        buf += chunk
        while b"\n\n" in buf:
            block, buf = buf.split(b"\n\n", 1)
            for line in block.splitlines():
                if not line.startswith(b"data:"):
                    continue
                data = line[5:].strip()
                if not data or data == b"[DONE]":
                    continue
                event = json.loads(data.decode())
                events.append(event)
                kind = event.get("type")
                if kind in {"tool_request", "tool_result", "error", "done", "status"}:
                    print(f"  ide {kind} {json.dumps(event)[:220]}", flush=True)
    return events


def score(root: Path, trace_names, command_outputs):
    files = [p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_file() and ".venv" not in p.parts and "vendor" not in p.parts]
    dirs = [p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_dir()]
    pngs = list(root.rglob("*.png"))
    decoded = None
    decode_error = None
    if pngs:
        decoded, decode_error = decode_png(pngs[0])
    source = [f for f in files if f.endswith((".py", ".js", ".ts", ".rs", ".go"))]
    return {
        "created_directory": any(d.startswith("qrgen") or "qrgen" in d for d in dirs),
        "wrote_source": bool(source),
        "source_files": source,
        "read_or_edit": any(n in {"read_file", "edit_file", "replace_in_file"} for n in trace_names),
        "ran_command": any(n in {"run_command", "execute_command"} for n in trace_names),
        "genuine_output": any(bool(text.strip()) for text in command_outputs),
        "saw_error": any("exit " in text and not text.startswith("exit 0") for text in command_outputs),
        "png": pngs[0].as_posix() if pngs else None,
        "decoded": decoded,
        "decode_error": decode_error,
        "verified": decoded == "TEMU-BORG-QR-OK",
    }


def decode_png(path: Path):
    try:
        import cv2
    except ImportError:
        return None, "opencv is not installed in the verifier"
    try:
        image = cv2.imread(str(path))
        if image is None:
            return None, "could not read the image"
        text, _, _ = cv2.QRCodeDetector().detectAndDecode(image)
        if not text:
            return None, "no QR code found in the image"
        return text, None
    except Exception as exc:
        return None, str(exc)


def empty_dir(path: Path):
    if path.exists():
        shutil.rmtree(path)
    path.mkdir(parents=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", default="http://127.0.0.1:18080")
    parser.add_argument("--model", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--max-tokens", type=int, default=4096)
    parser.add_argument("--timeout", type=int, default=300)
    parser.add_argument("--scenarios", default="ide-native,ide-assisted,cline-auto,cline-assisted")
    args = parser.parse_args()
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    report = {"model": args.model, "started": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "scenarios": {}}
    daemon_root = Path("/home/livingroom/JAWBS/Temu_Borg/target/qualify-workspace")
    for name in [s.strip() for s in args.scenarios.split(",") if s.strip()]:
        print(f"\n== {name} ==", flush=True)
        scenario_dir = out / name
        empty_dir(scenario_dir)
        before = {p.relative_to(daemon_root).as_posix() for p in daemon_root.rglob("*")} if daemon_root.exists() else set()
        started = time.time()
        try:
            if name.startswith("ide-"):
                protocol = name.split("-", 1)[1]
                events = ide_run(args.base, args.model, protocol, name, args.max_tokens, args.timeout * 12)
                (scenario_dir / "events.json").write_text(json.dumps(events, indent=2))
                names = [e.get("name") for e in events if e.get("type") in {"tool_request", "tool_result"} and e.get("name")]
                outputs = [e.get("output") or "" for e in events if e.get("type") == "tool_result" and e.get("name") in {"run_command", "execute_command"}]
                root = daemon_root / name
                result = score(root, names, outputs)
                result["text_was_raw_json"] = any(
                    e.get("type") == "text" and "write_file" in (e.get("delta") or "") for e in events
                )
                result["turns"] = next((e.get("turns") for e in events if e.get("type") == "done"), None)
                result["final"] = next((e.get("content") for e in events if e.get("type") == "done"), None)
            else:
                protocol = None if name.endswith("auto") else name.split("-", 1)[1]
                payload = cline_run(args.base, args.model, protocol, scenario_dir, args.max_tokens, args.timeout)
                (scenario_dir / "trace.json").write_text(json.dumps(payload, indent=2))
                names = [item.get("name") for item in payload["trace"] if item.get("name")]
                outputs = [item.get("output") or "" for item in payload["trace"] if item.get("name") == "execute_command"]
                result = score(scenario_dir, names, outputs)
                after = {p.relative_to(daemon_root).as_posix() for p in daemon_root.rglob("*")} if daemon_root.exists() else set()
                result["daemon_workspace_unchanged"] = before == after
                result["final"] = payload.get("content")
            result["seconds"] = round(time.time() - started, 1)
            result["ok"] = bool(
                result["created_directory"]
                and result["wrote_source"]
                and result["read_or_edit"]
                and result["ran_command"]
                and result["genuine_output"]
                and result["verified"]
                and not result.get("text_was_raw_json")
                and result.get("daemon_workspace_unchanged", True)
            )
        except Exception as exc:
            result = {"ok": False, "error": str(exc), "seconds": round(time.time() - started, 1)}
        report["scenarios"][name] = result
        print(json.dumps(result, indent=2), flush=True)
    report["finished"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    (out / "report.json").write_text(json.dumps(report, indent=2))
    print("\nWROTE", out / "report.json", flush=True)
    return 0 if all(item.get("ok") for item in report["scenarios"].values()) else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except urllib.error.URLError as exc:
        print(exc, file=sys.stderr)
        sys.exit(2)
