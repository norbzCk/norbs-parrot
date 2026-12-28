#!/usr/bin/env bash
# Phase 3 mock smoke test: profiles, MCP, web fetch, memory/skills, delegate, doctor.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

cargo build --offline
BIN="$ROOT/target/debug/norbs-parrot"
TMP="$(mktemp -d)"
MODEL_PORT=18083
WEB_PORT=18082
cleanup() {
  for pid in "${WEB_PID:-}" "${MODEL_PID:-}"; do
    if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || true; fi
  done
  rm -rf "$TMP"
}
trap cleanup EXIT

export HOME="$TMP/home"
export MOCK_KEY="mock-key-super-secret-123"
mkdir -p "$HOME" "$TMP/ws" "$TMP/web"
printf 'hello world\n' >"$TMP/ws/hello.txt"
printf 'local web page\n' >"$TMP/web/index.txt"

MOCK_PORT="$MODEL_PORT" python3 tests/mock_model.py >"$TMP/mock.log" 2>&1 &
MODEL_PID=$!
python3 -m http.server "$WEB_PORT" --bind 127.0.0.1 --directory "$TMP/web" >"$TMP/web.log" 2>&1 &
WEB_PID=$!

python3 - "$MODEL_PORT" "$WEB_PORT" <<'PY'
import os, sys, time, urllib.request
model_port, web_port = sys.argv[1], sys.argv[2]
for url in (f"http://127.0.0.1:{model_port}/v1/models", f"http://127.0.0.1:{web_port}/index.txt"):
    last = None
    for _ in range(80):
        try:
            urllib.request.urlopen(url, timeout=0.5).read()
            break
        except Exception as e:
            last = e
            time.sleep(0.1)
    else:
        raise SystemExit(f"server did not start: {url}: {last}")
PY

cat >"$TMP/config.toml" <<CFG
default_profile = "local"

[llm]
base_url = "http://127.0.0.1:$MODEL_PORT/v1"
api_key = "lm-studio"
model = "mock-model"
temperature = 0.0
max_turns = 8
history_budget_chars = 24000
max_response_tokens = 512

[agent]
workspace = "."
allowed_commands = ["python3", "ls", "cat", "grep"]
mode = "auto"
nudge_on_no_tools = false
auto_approve_commands = []

[[profiles]]
name = "remote"
base_url = "http://127.0.0.1:$MODEL_PORT/v1"
api_key_env = "MOCK_KEY"
model = "mock-model"
remote = true

[escalation]
profile = "remote"
triggers = ["manual"]

[web]
allow = []
allow_localhost = true
max_redirects = 3
timeout_secs = 5

[agents]
subagent_profile = "local"

[[mcp_servers]]
name = "mock"
transport = "stdio"
command = "python3"
args = ["$ROOT/tests/mock_mcp.py"]
enabled = true
timeout_secs = 5
trust = "trusted"
CFG

# Workspace is a git repo with identity so doctor has no git warnings.
git -C "$TMP/ws" init -q -b main
git -C "$TMP/ws" config user.email smoke@example.invalid
git -C "$TMP/ws" config user.name Smoke
git -C "$TMP/ws" add -A
git -C "$TMP/ws" commit -q -m init

# 1. Doctor passes against the mock server, MCP mock and tool-call probe.
"$BIN" --config "$TMP/config.toml" doctor >"$TMP/doctor.txt" 2>&1
grep -q "PASS.*config" "$TMP/doctor.txt"
grep -q "PASS.*llm" "$TMP/doctor.txt"
grep -q "PASS.*model" "$TMP/doctor.txt"
grep -q "PASS.*tool_probe" "$TMP/doctor.txt"
grep -q "PASS.*mcp" "$TMP/doctor.txt"
if grep -q "FAIL" "$TMP/doctor.txt"; then
  cat "$TMP/doctor.txt"; exit 1
fi
if grep -q "$MOCK_KEY" "$TMP/doctor.txt"; then
  echo "smoke-p3: doctor leaked a secret" >&2; exit 1
fi
echo "smoke-p3: doctor ok"

"$BIN" --config "$TMP/config.toml" doctor --json >"$TMP/doctor.json" 2>"$TMP/doctor.json.err"
python3 - "$TMP/doctor.json" <<'PY'
import json, sys
report = json.load(open(sys.argv[1]))
assert report["ok"] is True, report
names = {c["name"] for c in report["checks"]}
for required in ("config", "llm", "model", "tool_probe", "mcp", "git", "workspace"):
    assert required in names, (required, names)
assert all(c["status"] in ("PASS", "WARN", "FAIL") for c in report["checks"])
PY
echo "smoke-p3: doctor --json ok"

if "$BIN" --config "$TMP/bad-config.toml" doctor >"$TMP/bad-doctor.txt" 2>&1; then
  echo "smoke-p3: doctor should fail on an invalid config" >&2; exit 1
fi
grep -q "FAIL.*config" "$TMP/bad-doctor.txt"
echo "smoke-p3: doctor catches invalid config"

# 2. MCP stdio server mounts tools and executes a read-only call in plan mode.
"$BIN" --config "$TMP/config.toml" run MCP_DEMO -w "$TMP/ws" -m plan >"$TMP/mcp.txt" 2>&1
grep -q "MCP echo returned hi." "$TMP/mcp.txt"
echo "smoke-p3: MCP stdio tool call ok"

# 3. web_fetch reaches an allow-localhost test server.
"$BIN" --config "$TMP/config.toml" run WEB_DEMO -w "$TMP/ws" -m plan >"$TMP/web.txt" 2>&1
grep -q "Fetched the local page." "$TMP/web.txt"
if grep -q $'\x1b' "$TMP/web.txt"; then
  echo "smoke-p3: non-TTY output contains ANSI escapes" >&2; exit 1
fi
echo "smoke-p3: web_fetch localhost ok"

# 4. Memory notes and skills are saved/loaded.
"$BIN" --config "$TMP/config.toml" run MEMORY_DEMO -w "$TMP/ws" -m auto >"$TMP/memory.txt" 2>&1
grep -q "Remembered the note and loaded the skill." "$TMP/memory.txt"
if ! grep -R -q "prefer small focused commits" "$HOME/.local/share/norbs-parrot/memory"; then
  echo "smoke-p3: memory note was not saved" >&2; exit 1
fi
echo "smoke-p3: memory/skills ok"

# 5. Delegate subagent runs read-only and logs its parent session.
"$BIN" --config "$TMP/config.toml" run DELEGATE_DEMO -w "$TMP/ws" -m plan >"$TMP/delegate.txt" 2>&1
grep -q "Delegated exploration and summarized." "$TMP/delegate.txt"
grep -q '"parent_session"' "$HOME/.local/share/norbs-parrot/runs.jsonl"
echo "smoke-p3: delegate ok"

# 6. Explicit --profile works for run and eval; profile is recorded.
"$BIN" --config "$TMP/config.toml" run GOLDEN -w "$TMP/ws" -m ask --profile remote >"$TMP/profile.txt" 2>&1
grep -q "Read hello.txt." "$TMP/profile.txt"
grep -q "remote" "$TMP/profile.txt"
"$BIN" --config "$TMP/config.toml" eval evals --task plan-question --profile remote --json >"$TMP/eval.txt" 2>&1
grep -q "1/1 tasks passed" "$TMP/eval.txt"
python3 - "$HOME/.local/share/norbs-parrot" <<'PY'
import glob, json, os, sys
reports = sorted(glob.glob(os.path.join(sys.argv[1], "evals", "*.json")), key=os.path.getmtime)
assert reports, "no eval report written"
report = json.load(open(reports[-1]))
assert report.get("profile") == "remote", report
PY
echo "smoke-p3: profiles/--profile ok"

# 7. Secrets are not written to sessions or logs.
if grep -R -q "$MOCK_KEY" "$HOME/.local/share/norbs-parrot"; then
  echo "smoke-p3: secret leaked into data dir" >&2; exit 1
fi
echo "smoke-p3: secret scrubbing ok"

echo "smoke-p3: all checks passed"
