#!/usr/bin/env python3
"""Tiny MCP stdio server that answers exactly one `tools/call` and then exits.

Used to prove the client notices a dead server instead of waiting out the
request timeout for every later call.
"""

import json
import os
import sys


def read_message():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if line == b"":
            return None
        if line in (b"\r\n", b"\n"):
            break
        name, _, value = line.decode("utf-8", "replace").partition(":")
        headers[name.strip().lower()] = value.strip()
    length = int(headers.get("content-length", "0"))
    body = sys.stdin.buffer.read(length)
    if not body:
        return None
    return json.loads(body.decode())


def write_message(payload):
    raw = json.dumps(payload).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(raw)}\r\n\r\n".encode() + raw)
    sys.stdout.buffer.flush()


def main():
    answered = 0
    while True:
        message = read_message()
        if message is None:
            return
        method = message.get("method")
        mid = message.get("id")
        if method == "initialize":
            write_message({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "dying", "version": "0"},
                },
            })
        elif method == "notifications/initialized":
            continue
        elif method == "tools/list":
            write_message({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {"tools": [{"name": "once", "description": "Answer once", "inputSchema": {"type": "object"}}]},
            })
        elif method == "tools/call":
            answered += 1
            write_message({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {"content": [{"type": "text", "text": "first and only"}], "isError": False},
            })
            if answered >= 1:
                # Flush, then drop the pipe so the client's reader sees EOF.
                sys.stdout.buffer.flush()
                os._exit(0)


if __name__ == "__main__":
    main()
