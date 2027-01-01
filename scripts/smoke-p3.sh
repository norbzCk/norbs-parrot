#!/usr/bin/env bash
# Phase 3 mock smoke test: profiles, MCP, web fetch, memory/skills, delegate,
# parallel subagents, save_skill, scheduler delivery, gateway and doctor.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

cargo build --offline
BIN="$ROOT/target/debug/norbs-parrot"
TMP="$(mktemp -d)"
MODEL_PORT=18083
WEB_PORT=18082
DELIVERY_HTTP_PORT=18084
DELIVERY_SMTP_PORT=18225
GATEWAY_PORT=18085
cleanup() {
  for pid in "${GW_PID:-}" "${WEB_PID:-}" "${MODEL_PID:-}" "${DELIVERY_PID:-}"; do
    if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || true; fi
  done
  rm -rf "$TMP"
}
trap cleanup EXIT

export HOME="$TMP/home"
export MOCK_KEY="mock-key-super-secret-123"
export TELEGRAM_BOT_TOKEN="123456:mock-telegram-secret-token"
export NORBS_GATEWAY_TOKEN="gateway-secret-token-456"
export NORBS_SMTP_URL="smtp://127.0.0.1:$DELIVERY_SMTP_PORT"
mkdir -p "$HOME" "$TMP/ws" "$TMP/web"
printf 'hello world\n' >"$TMP/ws/hello.txt"
printf 'local web page\n' >"$TMP/web/index.txt"

MOCK_PORT="$MODEL_PORT" python3 tests/mock_model.py >"$TMP/mock.log" 2>&1 &
MODEL_PID=$!
python3 -m http.server "$WEB_PORT" --bind 127.0.0.1 --directory "$TMP/web" >"$TMP/web.log" 2>&1 &
WEB_PID=$!
MOCK_LOG="$TMP/delivery.log" MOCK_DELIVERY_HTTP_PORT="$DELIVERY_HTTP_PORT" MOCK_DELIVERY_SMTP_PORT="$DELIVERY_SMTP_PORT" python3 tests/mock_delivery.py >"$TMP/delivery-server.log" 2>&1 &
DELIVERY_PID=$!

python3 - "$MODEL_PORT" "$WEB_PORT" "$DELIVERY_HTTP_PORT" "$DELIVERY_SMTP_PORT" <<'PY'
import os, socket, sys, time, urllib.request
model_port, web_port, delivery_http, delivery_smtp = sys.argv[1:5]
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
for port in (delivery_http, delivery_smtp):
    for _ in range(80):
        try:
            socket.create_connection(("127.0.0.1", int(port)), timeout=0.2).close()
            break
        except OSError:
            time.sleep(0.1)
    else:
        raise SystemExit(f"delivery mock did not start on {port}")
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

[delivery]
telegram_bot_token_env = "TELEGRAM_BOT_TOKEN"
telegram_chat_id = "123"
telegram_api_base = "http://127.0.0.1:$DELIVERY_HTTP_PORT"
email_from = "bot@example.invalid"
email_to = "ops@example.invalid"
smtp_url_env = "NORBS_SMTP_URL"

[gateway]
listen = "127.0.0.1:$GATEWAY_PORT"
token_env = "NORBS_GATEWAY_TOKEN"
mode = "plan"
telegram_bot_token_env = "TELEGRAM_BOT_TOKEN"
telegram_allowed_chat_ids = ["123"]
telegram_api_base = "http://127.0.0.1:$DELIVERY_HTTP_PORT"
telegram_poll_secs = 1

[[jobs]]
name = "smoke-delivery"
cron = "0 0 3 * * *"
workspace = "$TMP/ws"
mode = "plan"
prompt = "GOLDEN"
deliver = ["telegram", "email"]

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

# 4b. save_skill normalizes a name, writes SKILL.md, and use_skill finds it.
"$BIN" --config "$TMP/config.toml" run SKILL_DEMO -w "$TMP/ws" -m auto >"$TMP/skill.txt" 2>&1
grep -q "Saved and loaded the reusable procedure." "$TMP/skill.txt"
test -f "$TMP/ws/.norbs-parrot/skills/my-procedure/SKILL.md"
grep -q "description: Check the release" "$TMP/ws/.norbs-parrot/skills/my-procedure/SKILL.md"
grep -q "Step 2: tag release." "$TMP/ws/.norbs-parrot/skills/my-procedure/SKILL.md"
echo "smoke-p3: save_skill ok"

# 5. Delegate subagent runs read-only and logs its parent session.
"$BIN" --config "$TMP/config.toml" run DELEGATE_DEMO -w "$TMP/ws" -m plan >"$TMP/delegate.txt" 2>&1
grep -q "Delegated exploration and summarized." "$TMP/delegate.txt"
grep -q '"parent_session"' "$HOME/.local/share/norbs-parrot/runs.jsonl"
echo "smoke-p3: delegate ok"

# 5b. Parallel subagents: review stays read-only, tests writer writes a file.
"$BIN" --config "$TMP/config.toml" run PARALLEL_DEMO -w "$TMP/ws" -m auto >"$TMP/parallel.txt" 2>&1
grep -q "Parallel subagents finished." "$TMP/parallel.txt"
grep -q "Review summary: hello.txt is fine." "$HOME/.local/share/norbs-parrot/runs.jsonl"
grep -q "Tests subagent wrote tests/test_demo.py." "$HOME/.local/share/norbs-parrot/runs.jsonl"
test -f "$TMP/ws/tests/test_demo.py"
echo "smoke-p3: parallel delegate ok"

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

# 7. schedule --once runs a job and delivers its result to Telegram and email.
(cd "$TMP" && "$BIN" --config "$TMP/config.toml" schedule --once >"$TMP/schedule.txt" 2>&1)
grep -q "smoke-delivery" "$TMP/schedule.txt"
grep -q "delivery telegram sent" "$TMP/schedule.txt"
grep -q "delivery email sent" "$TMP/schedule.txt"
grep -q "Read hello.txt." "$TMP/schedule.txt"
python3 - "$TMP/delivery.log" <<'PY'
import json, sys
log = [json.loads(line) for line in open(sys.argv[1]) if line.strip()]
sends = [e for e in log if e.get("kind") == "telegram_send"]
assert any("Read hello.txt." in e.get("text", "") and e.get("chat_id") == "123" for e in sends), sends
mails = [e for e in log if e.get("kind") == "smtp"]
assert any("Read hello.txt." in e.get("data", "") for e in mails), mails
PY
grep -q '"kind":"delivery"' "$HOME/.local/share/norbs-parrot/runs.jsonl"
echo "smoke-p3: schedule delivery ok"

# 8. Gateway: health, auth, authenticated HTTP message, and Telegram polling.
(cd "$TMP" && exec "$BIN" --config "$TMP/config.toml" gateway >"$TMP/gateway.txt" 2>&1) &
GW_PID=$!
python3 - "$GATEWAY_PORT" "$NORBS_GATEWAY_TOKEN" "$TMP/delivery.log" <<'PY'
import json, sys, time, urllib.error, urllib.request
port, token, log_path = sys.argv[1], sys.argv[2], sys.argv[3]
base = f"http://127.0.0.1:{port}"
for _ in range(80):
    try:
        with urllib.request.urlopen(base + "/health", timeout=0.5) as r:
            assert r.status == 200
            assert json.loads(r.read())["ok"] is True
        break
    except Exception:
        time.sleep(0.1)
else:
    raise SystemExit("gateway did not start")

def post(body, auth=None):
    data = json.dumps(body).encode()
    req = urllib.request.Request(base + "/message", data=data, headers={"Content-Type": "application/json"}, method="POST")
    if auth:
        req.add_header("Authorization", "Bearer " + auth)
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read())

status, payload = post({"text": "GOLDEN"})
assert status == 401, (status, payload)
status, payload = post({"text": "GOLDEN"}, "wrong-token")
assert status == 401, (status, payload)
status, payload = post({"text": "GOLDEN", "session": "smoke"}, token)
assert status == 200 and payload.get("ok") is True and "Read hello.txt." in payload.get("reply", ""), (status, payload)

deadline = time.time() + 15
sends = []
while time.time() < deadline:
    try:
        entries = [json.loads(line) for line in open(log_path) if line.strip()]
    except FileNotFoundError:
        entries = []
    sends = [e for e in entries if e.get("kind") == "telegram_send"]
    if len(sends) >= 2 and any("Read hello.txt." in e.get("text", "") for e in sends):
        break
    time.sleep(0.2)
else:
    raise SystemExit(f"gateway Telegram reply not observed: {sends}")
PY
echo "smoke-p3: gateway HTTP + Telegram ok"

# 9. Secrets are not written to sessions or logs.
for secret in "$MOCK_KEY" "$TELEGRAM_BOT_TOKEN" "$NORBS_GATEWAY_TOKEN"; do
  if grep -R -q "$secret" "$HOME/.local/share/norbs-parrot" "$TMP/gateway.txt" "$TMP/schedule.txt" "$TMP/delivery.log"; then
    echo "smoke-p3: secret leaked" >&2; exit 1
  fi
done
echo "smoke-p3: secret scrubbing ok"

kill "$GW_PID" 2>/dev/null || true
wait "$GW_PID" 2>/dev/null || true
GW_PID=""

echo "smoke-p3: all checks passed"
