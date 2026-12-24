# norbs-parrot: notes for coding agents

Rust CLI coding agent built on Rig 0.47, talking to a local OpenAI-compatible server (LM Studio).

## Commands
- Build: `cargo build`
- Test: `cargo test` (all tests must pass; they never need a running model)
- Lint: `cargo clippy --all-targets` (keep it warning-free)
- Smoke (mock model, no real LLM): `scripts/smoke.sh`

## Layout
- `src/tools/`: one file per tool group (`files`, `search`, `shell`, `git`, `sandbox`, `todo`)
- `src/policy.rs`: permission modes and approval prompts (`plan`, `ask`, `auto-edit`, `auto`)
- `src/run.rs`: shared streaming/event pipeline for run/chat/schedule/eval; `src/ui.rs`: rendering
- `src/chat.rs`: interactive chat (`/mode`, `/todo`, `/undo`, `/diff`, `/accept`, `/discard`)
- `src/checkpoint.rs`: per-run file snapshots and undo; `src/isolate.rs`: `--isolate` worktrees
- `src/session.rs`: saved conversations; `src/runlog.rs`: JSONL run log and `runs`
- `src/eval.rs`: scripted eval tasks and reports; `evals/`: task fixtures
- `tests/mock_model.py`: scripted OpenAI-compatible mock server for tests and smoke

## Conventions
- Tools report expected failures as `Ok("ERROR: ...")` (see `tools::err`) so the model can recover; never panic in a tool.
- Anything that changes state (edit, write, command, commit, push) must go through `Policy::authorize`.
- New logic gets unit tests next to it; prefer pure functions that can be tested without a model.
- File edits/writes snapshot before writing (`CheckpointStore`) so `/undo` can restore them; keep `.norbs-parrot/checkpoints` ignored by git (`tools::git` noise pathspecs).

## Do not
- Do not weaken the sandbox, the protected-branch rule or the secrets check without discussion.
