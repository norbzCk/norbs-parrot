# norbs-parrot: notes for coding agents

Rust CLI coding agent built on Rig 0.47, talking to a local OpenAI-compatible server (LM Studio).

## Commands
- Build: `cargo build`
- Test: `cargo test` (all tests must pass; they never need a running model)
- Lint: `cargo clippy --all-targets` (keep it warning-free)

## Layout
- `src/tools/`: one file per tool group (`files`, `search`, `shell`, `git`, `sandbox`)
- `src/policy.rs`: permission modes and approval prompts (`plan`, `ask`, `auto-edit`, `auto`)
- `src/ui.rs`: terminal rendering and the run loop; `src/chat.rs`: interactive chat
- `src/session.rs`: saved conversations and history trimming; `src/runlog.rs`: JSONL run log

## Conventions
- Tools report expected failures as `Ok("ERROR: ...")` (see `tools::err`) so the model can recover; never panic in a tool.
- Anything that changes state (edit, write, command, commit, push) must go through `Policy::authorize`.
- New logic gets unit tests next to it; prefer pure functions that can be tested without a model.

## Do not
- Do not weaken the sandbox, the protected-branch rule or the secrets check without discussion.
