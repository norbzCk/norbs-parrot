# norbs-parrot: notes for coding agents

Rust CLI coding agent built on Rig 0.47, talking to a local OpenAI-compatible server (LM Studio).

## Commands
- Build: `cargo build`
- Test: `cargo test` (all tests must pass; they never need a running model)
- Lint: `cargo clippy --all-targets` (keep it warning-free)
- Smoke (mock model, no real LLM): `scripts/smoke.sh`

## Layout
- `src/tools/`: one file per tool group (`files`, `search`, `shell`, `git`, `sandbox`, `todo`, `web`, `memory`, `delegate`)
- `src/policy.rs`: permission modes and approval prompts (`plan`, `ask`, `auto-edit`, `auto`)
- `src/profile.rs`, `src/redact.rs`: model profiles, escalation signals, secret scrubbing
- `src/mcp.rs`: MCP stdio/http client, tool filters/caps, DynamicTool mounting
- `src/memory.rs`, `src/skills.rs`, `skills/`: persistent notes and discoverable skills
- `src/doctor.rs`: `doctor` PASS/WARN/FAIL diagnostics
- `src/run.rs`: shared streaming/event pipeline for run/chat/schedule/eval/gateway; `src/ui.rs`: rendering
- `src/delivery.rs`: Telegram/email delivery for scheduled jobs; `src/gateway.rs`: HTTP/Telegram messaging gateway
- `src/chat.rs`: interactive chat (`/mode`, `/todo`, `/undo`, `/diff`, `/accept`, `/discard`)
- `src/tui.rs`: ratatui full-screen UI (`tui`, plan/auto only, streaming/scroll, `/help` `/mode` `/model` `/clear`)
- `src/checkpoint.rs`: per-run file snapshots and undo; `src/isolate.rs`: `--isolate` worktrees
- `src/session.rs`: saved conversations; `src/runlog.rs`: JSONL run log and `runs`; gateway Telegram offset lives under `<data dir>/gateway/`
- `src/eval.rs`: scripted eval tasks and reports; `evals/`: task fixtures
- `tests/mock_model.py`: scripted OpenAI-compatible mock server for tests and smoke
- `tests/mock_mcp.py`: minimal MCP stdio server for MCP tests and smoke
- `tests/mock_delivery.py`: mock Telegram Bot API + SMTP server for delivery/gateway smoke
- `scripts/smoke-p3.sh`: Phase 3 mock smoke (profiles, MCP, web, memory/skills, save_skill, parallel delegate, delivery, gateway, doctor)
- `scripts/norbs-parrot.service`: systemd user unit for `schedule`

## Conventions
- Tools report expected failures as `Ok("ERROR: ...")` (see `tools::err`) so the model can recover; never panic in a tool.
- Anything that changes state (edit, write, command, commit, push) must go through `Policy::authorize`.
- New logic gets unit tests next to it; prefer pure functions that can be tested without a model.
- Keep secrets out of prompts/logs/sessions: register values with `redact::register_secret`, use `api_key_env`/`headers_env`, and never print raw keys.
- Preserve compatibility: new config fields need `#[serde(default)]`; tools must stay exposed in every mode (policy decides approvals), and non-TTY output must not contain ANSI.
- File edits/writes snapshot before writing (`CheckpointStore`) so `/undo` can restore them; keep `.norbs-parrot/checkpoints` ignored by git (`tools::git` noise pathspecs).

## Do not
- Do not weaken the sandbox, the protected-branch rule or the secrets check without discussion.
