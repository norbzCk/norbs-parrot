#!/usr/bin/env bash
# Measure raw model latency through the configured OpenAI-compatible server.
# Usage: scripts/bench.sh [config.toml]
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CFG="${1:-$ROOT/config.toml}"

python3 - "$CFG" <<'PY'
import json
import pathlib
import sys
import time
import urllib.request

cfg_path = pathlib.Path(sys.argv[1])
try:
    import tomllib
except ModuleNotFoundError:
    tomllib = None
if tomllib is None:
    raise SystemExit("python3.11+ is required for tomllib")
cfg = tomllib.loads(cfg_path.read_text())
url = cfg["llm"]["base_url"].rstrip("/") + "/chat/completions"
model = cfg["llm"]["model"]
api_key = cfg["llm"].get("api_key", "")

def call(label, messages, max_tokens):
    body = {"model": model, "messages": messages, "max_tokens": max_tokens, "temperature": 0.0, "stream": False}
    headers = {"Content-Type": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    req = urllib.request.Request(url, data=json.dumps(body).encode(), headers=headers)
    start = time.perf_counter()
    with urllib.request.urlopen(req, timeout=300) as resp:
        data = json.load(resp)
    elapsed = time.perf_counter() - start
    usage = data.get("usage", {})
    prompt_tokens = usage.get("prompt_tokens", 0)
    completion_tokens = usage.get("completion_tokens", 0)
    total_tokens = usage.get("total_tokens", prompt_tokens + completion_tokens)
    rate = total_tokens / elapsed if elapsed else 0.0
    print(f"{label}: {elapsed:.2f}s  prompt={prompt_tokens}  completion={completion_tokens}  total_tokens/s={rate:.1f}")

short = [{"role": "user", "content": "Reply with OK only."}]
long = [{"role": "user", "content": "Explain this sentence in detail: the quick brown fox jumps over the lazy dog. " * 120}]
call("short", short, 5)
call("long-prompt", long, 16)

freq_path = pathlib.Path("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq")
if freq_path.exists():
    khz = int(freq_path.read_text().strip())
    print(f"cpu0 current frequency: {khz / 1_000_000:.2f} GHz")
    if khz < 1_000_000:
        print("WARNING: CPU is running below 1 GHz; LLM latency will be much worse. "
              "Check power/thermal state or reboot after suspend.")
PY
