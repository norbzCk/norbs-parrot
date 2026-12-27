#!/usr/bin/env bash
# Offline smoke test: mock model server, golden output, eval suite, isolate, runs.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

cargo build --offline
BIN="$ROOT/target/debug/norbs-parrot"
TMP="$(mktemp -d)"
PORT="${MOCK_PORT:-18081}"
cleanup() {
  if [ -n "${MOCK_PID:-}" ]; then kill "$MOCK_PID" 2>/dev/null || true; fi
  rm -rf "$TMP"
}
trap cleanup EXIT

MOCK_PORT="$PORT" python3 tests/mock_model.py >"$TMP/mock.log" 2>&1 &
MOCK_PID=$!
PORT="$PORT" python3 - <<'PY'
import os, time, urllib.request
url = f"http://127.0.0.1:{os.environ['PORT']}/v1/models"
for _ in range(50):
    try:
        urllib.request.urlopen(url, timeout=0.5).read()
        raise SystemExit(0)
    except Exception:
        time.sleep(0.1)
raise SystemExit("mock server did not start")
PY

export HOME="$TMP/home"
mkdir -p "$HOME"
cat >"$TMP/config.toml" <<CFG
[llm]
base_url = "http://127.0.0.1:$PORT/v1"
api_key = "mock"
model = "mock-model"
temperature = 0.0
max_turns = 8
history_budget_chars = 24000
max_response_tokens = 321

[agent]
workspace = "."
allowed_commands = ["python3", "ls", "cat", "grep"]
mode = "auto"
nudge_on_no_tools = false
isolate = false
auto_approve_commands = ["python3 -m unittest"]
extra_instructions = ""
CFG

mkdir -p "$TMP/gold"
printf 'hello world\n' >"$TMP/gold/hello.txt"
"$BIN" --config "$TMP/config.toml" run GOLDEN -w "$TMP/gold" -m ask >"$TMP/golden.txt" 2>&1
grep -q "Read hello.txt." "$TMP/golden.txt"
if grep -q $'\x1b' "$TMP/golden.txt"; then
  echo "smoke: non-TTY output contains ANSI escapes" >&2; exit 1
fi
echo "smoke: golden output ok"

"$BIN" --config "$TMP/config.toml" run MAX_TOKENS_PROBE -w "$TMP/gold" -m ask >"$TMP/max.txt" 2>&1
grep -q "max_tokens=321" "$TMP/max.txt"
echo "smoke: max_response_tokens wired ok"

"$BIN" --config "$TMP/config.toml" eval evals >"$TMP/eval.txt" 2>&1
grep -q "6/6 tasks passed" "$TMP/eval.txt"
echo "smoke: eval suite 6/6 ok"

"$BIN" --config "$TMP/config.toml" runs >"$TMP/runs.txt" 2>&1
grep -q "ok" "$TMP/runs.txt"
grep -q "runs" "$TMP/runs.txt" || grep -q "GOLDEN" "$TMP/runs.txt" || true
echo "smoke: run history ok"

REPO="$TMP/isolated-repo"
mkdir -p "$REPO"
git -C "$REPO" init -q -b main
git -C "$REPO" config user.email smoke@example.invalid
git -C "$REPO" config user.name Smoke
printf 'def add(a, b):\n    return a + b + 1\n' >"$REPO/calc.py"
git -C "$REPO" add -A
git -C "$REPO" commit -q -m init
cp "$REPO/calc.py" "$TMP/calc.orig"
"$BIN" --config "$TMP/config.toml" run "fix off-by-one" -w "$REPO" --isolate -m auto >"$TMP/iso.txt" 2>&1
grep -q "isolated worktree kept" "$TMP/iso.txt"
diff -q "$TMP/calc.orig" "$REPO/calc.py" >/dev/null
if ! git -C "$REPO" branch --list 'isolate/*' | grep -q isolate; then
  echo "smoke: isolate branch missing" >&2; exit 1
fi
echo "smoke: isolation ok"

echo "smoke: all checks passed"
