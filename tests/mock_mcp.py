#!/usr/bin/env python3
"""Minimal MCP stdio server for tests: tools echo (read-only) and write."""
import json
import sys


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def result(msg, value):
    msg_id = msg.get("id")
    if msg_id is not None:
        send({"jsonrpc": "2.0", "id": msg_id, "result": value})


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        method = msg.get("method")
        params = msg.get("params") or {}
        if method == "initialize":
            result(msg, {
                "protocolVersion": params.get("protocolVersion", "2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-mcp", "version": "0.1.0"},
            })
        elif method == "notifications/initialized":
            continue
        elif method == "ping":
            result(msg, {})
        elif method == "tools/list":
            result(msg, {"tools": [
                {
                    "name": "echo",
                    "description": "Echo text back (read-only)",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"],
                    },
                    "annotations": {"readOnlyHint": True},
                },
                {
                    "name": "write",
                    "description": "Pretend to write something",
                    "inputSchema": {"type": "object", "properties": {}},
                },
            ]})
        elif method == "tools/call":
            name = params.get("name", "")
            args = params.get("arguments") or {}
            if name == "echo":
                text = "echo:" + str(args.get("text", ""))
                result(msg, {"content": [{"type": "text", "text": text}], "isError": False})
            elif name == "write":
                result(msg, {"content": [{"type": "text", "text": "wrote"}], "isError": False})
            else:
                result(msg, {"content": [{"type": "text", "text": "unknown tool"}], "isError": True})
        elif msg.get("id") is not None:
            send({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": "method not found"}})


if __name__ == "__main__":
    main()
