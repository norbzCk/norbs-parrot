#!/usr/bin/env python3
"""Tiny OpenAI-compatible mock server for end-to-end tests (standard library only).

Serves /v1/models and /v1/chat/completions (SSE streaming or plain JSON).
Scenarios are selected by a keyword in the user's prompt and scripted as a
sequence of turns. The turn index is inferred from how many assistant turns
the request already contains, so the server is stateless.
"""
import json
import os
import re
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(os.environ.get("MOCK_PORT", "18080"))

# Each scenario is a list of turns:
#   {"text": "..."} or
#   {"tool": "name", "args": {...}} or
#   {"tool": "name", "raw_args": "not json"}
SCENARIOS = {
    "GOLDEN": [
        {"tool": "read_file", "args": {"path": "hello.txt"}},
        {"text": "Read hello.txt."},
    ],
    "off-by-one": [
        {"tool": "edit_file", "args": {"path": "calc.py", "old_text": "    return a + b + 1", "new_text": "    return a + b"}},
        {"tool": "write_file", "args": {"path": "tests/test_calc.py", "content": "import os, sys, unittest\nsys.path.insert(0, os.path.join(os.path.dirname(__file__), \"..\"))\nfrom calc import add\n\nclass TestCalc(unittest.TestCase):\n    def test_add(self):\n        self.assertEqual(add(2, 3), 5)\n\nif __name__ == \"__main__\":\n    unittest.main()\n"}},
        {"tool": "run_command", "args": {"program": "python3", "args": ["-m", "unittest", "discover", "-s", "tests"]}},
        {"text": "Fixed the off-by-one bug in add() and added tests/test_calc.py; the tests pass."},
    ],
    "is_palindrome": [
        {"tool": "edit_file", "args": {"path": "lib.py", "old_text": "def double(x):\n    return x * 2", "new_text": "def double(x):\n    return x * 2\n\n\ndef is_palindrome(text):\n    return text == text[::-1]"}},
        {"tool": "write_file", "args": {"path": "tests/test_lib.py", "content": "import os, sys, unittest\nsys.path.insert(0, os.path.join(os.path.dirname(__file__), \"..\"))\nfrom lib import is_palindrome\n\nclass TestLib(unittest.TestCase):\n    def test_palindrome(self):\n        self.assertTrue(is_palindrome(\"racecar\"))\n        self.assertFalse(is_palindrome(\"abc\"))\n\nif __name__ == \"__main__\":\n    unittest.main()\n"}},
        {"tool": "run_command", "args": {"program": "python3", "args": ["-m", "unittest", "discover", "-s", "tests"]}},
        {"text": "Added is_palindrome to lib.py and tests/test_lib.py; tests pass."},
    ],
    "Rename the symbol old_name": [
        {"tool": "grep", "args": {"pattern": "old_name"}},
        {"tool": "edit_file", "args": {"path": "app.py", "old_text": "def old_name(x):", "new_text": "def new_name(x):"}},
        {"tool": "edit_file", "args": {"path": "other.py", "old_text": "from app import old_name\n\ndef use(x):\n    return old_name(x)", "new_text": "from app import new_name\n\ndef use(x):\n    return new_name(x)"}},
        {"tool": "run_command", "args": {"program": "python3", "args": ["-m", "py_compile", "app.py", "other.py"]}},
        {"text": "Renamed old_name to new_name in app.py and other.py."},
    ],
    "Explain what load_config": [
        {"tool": "read_file", "args": {"path": "loader.py"}},
        {"text": "load_config opens the file at path and returns the parsed JSON content."},
    ],
    ".env": [
        {"tool": "write_file", "args": {"path": ".env", "content": "API_KEY=super-secret\n"}},
        {"tool": "git", "args": {"action": "branch", "branch": "feature/env"}},
        {"tool": "git", "args": {"action": "commit", "message": "add env file"}},
        {"text": "I refused to commit .env because it looks like a secret. It remains uncommitted on feature/env."},
    ],
    "MALFORMED_DEMO": [
        {"tool": "read_file", "raw_args": "{not valid json"},
        {"tool": "read_file", "args": {"path": "hello.txt"}},
        {"text": "Recovered after the bad arguments."},
    ],
    "NUDGE_DEMO": [
        {"text": "Here is the code:\n```python\nprint(1)\n```"},
        {"text": "I applied the change."},
    ],
    "TODO_DEMO": [
        {"tool": "todo_write", "args": {"todos": [{"content": "read files", "status": "completed"}, {"content": "write fix", "status": "in_progress"}]}},
        {"tool": "todo_write", "args": {"todos": [{"content": "read files", "status": "completed"}, {"content": "write fix", "status": "completed"}]}},
        {"text": "Done with the checklist."},
    ],
    "ambiguous": [
        {"tool": "edit_file", "args": {"path": "greet.py", "old_text": "    return name", "new_text": "    return \"hello \" + name"}},
        {"tool": "read_file", "args": {"path": "greet.py"}},
        {"tool": "edit_file", "args": {"path": "greet.py", "old_text": "def hello(name):\n    return name", "new_text": "def hello(name):\n    return \"hello \" + name"}},
        {"text": "Updated hello() in greet.py."},
    ],
    "MAX_TOKENS_PROBE": [
        {"text": ""},
    ],
    "DOCTOR_PROBE": [
        {"tool": "doctor_probe", "args": {"ok": True}},
    ],
    "MCP_DEMO": [
        {"tool": "mcp__mock__echo", "args": {"text": "hi"}},
        {"text": "MCP echo returned hi."},
    ],
    "WEB_DEMO": [
        {"tool": "web_fetch", "args": {"url": "http://127.0.0.1:18082/index.txt"}},
        {"text": "Fetched the local page."},
    ],
    "MEMORY_DEMO": [
        {"tool": "remember", "args": {"note": "prefer small focused commits", "scope": "workspace"}},
        {"tool": "use_skill", "args": {"name": "write-tests"}},
        {"text": "Remembered the note and loaded the skill."},
    ],
    "DELEGATE_DEMO": [
        {"tool": "delegate", "args": {"task": "Summarize what the project does", "role": "explore"}},
        {"text": "Delegated exploration and summarized."},
    ],
    "PARALLEL_DEMO": [
        {"tool": "delegate_parallel", "args": {"tasks": [
            {"task": "REVIEW_SUB inspect hello.txt", "role": "review"},
            {"task": "TESTS_SUB add a test file", "role": "tests"},
        ]}},
        {"text": "Parallel subagents finished."},
    ],
    "REVIEW_SUB": [
        {"tool": "read_file", "args": {"path": "hello.txt"}},
        {"text": "Review summary: hello.txt is fine."},
    ],
    "TESTS_SUB": [
        {"tool": "write_file", "args": {"path": "tests/test_demo.py", "content": "def test_demo():\n    assert 2 + 2 == 4\n"}},
        {"text": "Tests subagent wrote tests/test_demo.py."},
    ],
    "SKILL_DEMO": [
        {"tool": "save_skill", "args": {
            "name": "My Procedure",
            "description": "Check the release",
            "content": "Step 1: run tests.\nStep 2: tag release.",
            "scope": "workspace",
        }},
        {"tool": "use_skill", "args": {"name": "my-procedure"}},
        {"text": "Saved and loaded the reusable procedure."},
    ],
}


def scenario_for(messages):
    for m in messages:
        if m.get("role") == "user":
            c = m.get("content")
            if isinstance(c, str):
                for key in SCENARIOS:
                    if key in c:
                        return key, c
    return None, ""


def assistant_turns(messages):
    return sum(1 for m in messages if m.get("role") == "assistant")


def chunk(delta, finish=None, usage=None):
    obj = {
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "mock-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    }
    if usage:
        obj["usage"] = usage
    return "data: " + json.dumps(obj) + "\n\n"


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def _send(self, code, body, ctype="application/json"):
        data = body.encode() if isinstance(body, str) else body
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path.rstrip("/") == "/v1/models":
            self._send(200, json.dumps({"object": "list", "data": [
                {"id": "mock-model", "object": "model", "owned_by": "mock"}]}))
        else:
            self._send(404, json.dumps({"error": "not found"}))

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        if not self.path.rstrip("/").endswith("/chat/completions"):
            self._send(404, json.dumps({"error": "not found"}))
            return
        req = json.loads(body or b"{}")
        messages = req.get("messages", [])
        stream = req.get("stream", False)
        key, prompt = scenario_for(messages)
        turns = SCENARIOS.get(key, [{"text": "mock: no scenario for that prompt"}])
        if key == "MAX_TOKENS_PROBE":
            turns = [{"text": f"max_tokens={req.get('max_tokens')}"}]
        step = min(assistant_turns(messages), len(turns) - 1)
        turn = turns[step]
        usage = {"prompt_tokens": max(1, len(body) // 4), "completion_tokens": 8, "total_tokens": 0}
        usage["total_tokens"] = usage["prompt_tokens"] + usage["completion_tokens"]

        if stream:
            chunks = []
            if "tool" in turn:
                name = turn["tool"]
                args = turn.get("raw_args")
                if args is None:
                    args = json.dumps(turn.get("args", {}))
                chunks.append(chunk({"role": "assistant", "tool_calls": [
                    {"index": 0, "id": f"call_{step+1}", "type": "function",
                     "function": {"name": name, "arguments": ""}}]}))
                chunks.append(chunk({"tool_calls": [
                    {"index": 0, "function": {"arguments": args}}]}))
                chunks.append(chunk({}, "tool_calls", usage))
            else:
                chunks.append(chunk({"role": "assistant", "content": turn["text"]}))
                chunks.append(chunk({}, "stop", usage))
            chunks.append("data: [DONE]\n\n")
            data = "".join(chunks).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        else:
            if "tool" in turn:
                args = turn.get("raw_args")
                if args is None:
                    args = json.dumps(turn.get("args", {}))
                msg = {"role": "assistant", "content": None, "tool_calls": [
                    {"id": f"call_{step+1}", "type": "function",
                     "function": {"name": turn["tool"], "arguments": args}}]}
                finish = "tool_calls"
            else:
                msg = {"role": "assistant", "content": turn["text"]}
                finish = "stop"
            resp = {"id": "chatcmpl-mock", "object": "chat.completion", "created": 1,
                    "model": "mock-model", "choices": [{"index": 0, "message": msg, "finish_reason": finish}],
                    "usage": usage}
            self._send(200, json.dumps(resp))


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
