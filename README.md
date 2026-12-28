# norbs-parrot

A local coding agent for your terminal, built with [Rig](https://rig.rs) (Rust).
It talks to a model served by LM Studio (or any OpenAI-compatible server) and can
search and read code, make exact edits, run tests and use git, all inside one
workspace folder and under a permission mode you control.

## Requirements

- Rust 1.97 or newer (`rustup update stable`)
- LM Studio with a tool-capable model (for example Qwen3 4B Instruct 2507), server started
  from the **Developer** tab, context length 8192 or more
- git

## Setup

1. `cargo build`
2. `cargo run -- models` lists the model ids the server exposes. Copy one into `model` in `config.toml`.
3. Set `[agent] workspace` to the repo you want to work on (or pass `-w PATH` each time).
   Do not point it at norbs-parrot itself.

## Use

```bash
cargo run -- chat -w ~/projects/app                 # interactive (recommended)
cargo run -- chat -w ~/projects/app --resume        # continue the last conversation there
cargo run -- chat -w ~/projects/app -m plan         # start read-only
cargo run -- run "write tests for src/auth.py" -w ~/projects/app
cargo run -- schedule                               # run the cron jobs from config.toml
cargo run -- chat --isolate -w ~/projects/app       # work in a temp git worktree; review before accepting
cargo run -- run "fix the tests" -w ~/projects/app --isolate
cargo run -- runs                                   # recent runs (time, status, mode, tokens)
cargo run -- runs show <session-id>                 # tool calls/results for one session
cargo run -- eval evals                             # scripted tasks in temp copies of repos
cargo run -- eval evals --task fix-off-by-one --json
cargo run -- eval compare report-a.json report-b.json
cargo run -- doctor                               # config, server, model, tool-call probe, git, MCP
cargo run -- doctor --json
cargo run -- chat --profile remote                # explicit initial profile
```

`eval` runs each task's `task.toml` prompt unattended in a fresh temp copy of its `repo/` fixture,
evaluates checks (commands, file contents, branch/commits, answer text), prints PASS/FAIL with
turns/tools/tokens, and exits non-zero if a task fails. The six tasks under `evals/` are
mock-server verified; point `base_url`/`model` at your real server to score your model.

Build once with `cargo build --release` and use `./target/release/norbs-parrot` for speed.

Install it so it can be called from any project folder:

```bash
mkdir -p ~/.local/bin ~/.config/norbs-parrot
cp target/release/norbs-parrot ~/.local/bin/        # or target/debug/norbs-parrot
cp config.toml ~/.config/norbs-parrot/config.toml
```

Then from inside any project:

```bash
norbs-parrot chat                  # workspace = current directory
norbs-parrot run "fix the tests"   # one task in the current directory
norbs-parrot chat -w ~/Desktop     # target another folder
```

Config lookup order: `-c <path>`, then `./config.toml`, then
`~/.config/norbs-parrot/config.toml`, then `~/.config/devagent/config.toml`.

In chat: `/mode`, `/model [NAME]`, `/escalate`, `/mcp [reconnect NAME]`, `/memory [edit]`, `/forget N`,
`/skills`, `/todo`, `/undo [path]`, `/diff`, `/accept`, `/discard`, `/clear`, `/tools`, `/help`, `/exit`.
Ctrl-C stops the current task and keeps the chat open; Ctrl-D quits.

## Permission modes

| Mode | Edits and commits | Commands | Use it for |
| --- | --- | --- | --- |
| `plan` | refused | only trusted ones | exploring a codebase, getting a plan, unattended read-only jobs |
| `ask` (default) | you approve each one | untrusted ones ask | everyday work |
| `auto-edit` | automatic | untrusted ones ask | when you trust its edits and review the diff afterwards |
| `auto` | automatic | automatic | throwaway repos and sandboxes only |

"Trusted" commands are the prefixes in `auto_approve_commands` (`cargo test`, `python3 -m unittest`,
and so on). At an approval prompt: `y` approves, `n` declines, `d` shows the full preview (edits
show a unified diff with context and line numbers), and `a` approves that category for the rest
of the session (file changes, commits, or that exact command line; each is separate).
Ctrl-C at a prompt means no. Pushing always needs your approval in every mode and is
disabled in scheduled runs.

## What the agent can do

| Tool | Purpose |
| --- | --- |
| `read_file` | read a file, or a line range of it |
| `list_dir`, `glob` | explore the tree; find files by pattern |
| `grep` | regex search across the repo (respects `.gitignore`, skips binaries and build folders) |
| `edit_file` | replace exact text in a file (must match once, or use `replace_all`); safer than rewriting files |
| `write_file` | create a new file or replace one entirely |
| `run_command` | run an allowlisted program, no shell, 180 s timeout, secret-looking env vars removed |
| `git` | status, diff, log, create a branch, commit, push |
| `todo_write` | replace the full checklist for a multi-step task (`pending` / `in_progress` / `completed`, at most one in progress); shown live and saved with the session |
| `web_fetch` | GET a text/HTML/JSON URL with SSRF protection, redirect limits and byte caps; non-allow-listed hosts need approval |
| `remember` | save a short persistent note (workspace or global); secret-like notes are rejected |
| `use_skill` | load the full instructions of a skill listed in the prompt (max 6 KB) |
| `delegate` | run a read-only `explore` or `review` subagent and return a short summary |
| `mcp__<server>__<tool>` | tools from configured MCP servers (opt-in, filtered, capped and approved through policy) |

## Model profiles and escalation

`[llm]` is the implicit `local` profile. Add more `[[profiles]]` entries with a `base_url`, `model`,
optional `api_key_env` (the environment variable name, never the key), `temperature`, `max_turns`,
`history_budget_chars`, and `remote = true` for hosted providers. Select one with `--profile NAME`
on `run`, `chat` or `eval`, or `/model NAME` in chat. The first switch to a remote profile asks for
approval and the banner/footer/logs show the active profile. Optional `[escalation]` can switch to
a remote profile on `loop_guard`, `tool_errors`, `max_turns` or `manual` (`/escalate`); scheduled
jobs need `allow_escalation = true`. Unattended runs never escalate by default.

## MCP servers

Add `[[mcp_servers]]` blocks to `config.toml` (see the annotated template). Servers are opt-in and
connect in parallel at startup with a 10s timeout; failures warn and never block startup. Tool names
are sanitized to `mcp__<server>__<tool>` (max 64 chars, collision-safe). Use `allow_tools`/`deny_tools`
globs and `max_tools` to bound definitions, and `trust = "ask" | "read_only" | "trusted"` to control
plan/unattended access. Every MCP call goes through policy approval (args preview + optional always),
results are capped at 8 KB and wrapped as untrusted data. `/mcp` shows status and `/mcp reconnect NAME`
reconnects one server; child processes are closed on exit.

## Web fetch, subagents, memory and skills

`web_fetch` is GET-only, HTTPS-only by default (HTTP localhost only with `[web] allow_localhost`),
blocks private/loopback/link-local/multicast addresses on every hop including redirects, enforces
`max_redirects`/`timeout_secs`, caps downloads at 200 KB and returns at most 12 KB of text/HTML/JSON
wrapped as untrusted data. `[web] allow` lists exact hosts or `*.example.com` wildcards; other hosts
ask interactively and are refused in plan/unattended runs.

`delegate` runs a fresh read-only subagent (`role = "explore" | "review"`) with read/search tools
(review also gets git diff/log), no edits/commands/delegation, max 6 turns and a 3 KB summary. It uses
`[agents] subagent_profile` if set, otherwise the active profile.

Notes live in `<data dir>/memory/global.md` and `<workspace-hash>.md` (max 50 lines, 200 chars each,
deduped, secret-checked); at most 1.5 KB of newest notes is injected into the prompt. `/memory`
shows notes, `/memory edit` opens the workspace file in `$EDITOR`, `/forget N` removes one. Skills
are `SKILL.md` files in `<workspace>/.norbs-parrot/skills/<name>/` or `<data dir>/skills/`
(workspace wins); `write-tests`, `fix-failing-test` and `commit-message-style` ship built in. The
prompt lists at most 12 skills (descriptions <=120 chars); `use_skill` loads one on demand.

## Doctor

`norbs-parrot doctor` checks config parsing, LLM reachability, configured model presence, a scripted
tool-call probe, git/identity, workspace, data-dir writability, enabled MCP connections and remote
profile env vars. It prints PASS/WARN/FAIL with one-line fixes, supports `--json`, and exits non-zero
only on FAIL.

## Small-model safeguards

If a model replies with code or "here is the fix" but calls no tool, the agent shows a warning and
sends one short reminder to actually use `edit_file`/`write_file` (`nudge_on_no_tools = true` by
default; `eval` disables it for single-shot scoring). Malformed JSON tool arguments come back as an
`ERROR:` tool result instead of ending the run. Forgiving argument parsing accepts `"true"`/`"false"`,
numbers as strings, and `run_command` `args` as either an array or one command-line string (split
without a shell). A missing `old_text` error names the closest line and its similarity. Set
`[llm] max_response_tokens` (default 2048) to cap generation per model call and keep slow local
models from writing runaway replies.

## Checkpoints, undo and isolation

Before `edit_file` or `write_file` changes a file, the agent snapshots its previous content (once per
file per run) under `<workspace>/.norbs-parrot/checkpoints/<run-id>/<n>/<path>`. Metadata is written
to `index.json`, the session file and `runs.jsonl`; the directory is excluded from git through
`.git/info/exclude`. `/undo` restores all files from the latest run; `/undo <path>` restores one file
(multiple undos walk back through earlier runs). A new file created by the agent is deleted by undo.

`--isolate` (or `[agent] isolate = true`) creates a git worktree on a new branch under
`~/.agent-sandbox/` and points the agent there, so the original working tree is untouched. In chat,
`/diff` shows the isolated changes, `/accept` applies them to the original working tree and cleans
up the worktree/branch, and `/discard` throws the worktree/branch away. On normal exit the worktree
is kept and its path plus review/accept/discard instructions are printed.

## Project instructions: AGENTS.md

Put an `AGENTS.md` (or `.norbs-parrot/AGENTS.md`) in the workspace root and the agent reads it at
the start of every session: how to build and test, conventions, areas to avoid. Keep it short.
Treat it like code: an untrusted repo's AGENTS.md can try to steer the agent, which is another
reason to stay in `ask` mode on code you did not write.

## Where things are stored

`~/.local/share/norbs-parrot/` (or `$XDG_DATA_HOME/norbs-parrot/`):

- `sessions/`: saved conversations, one JSON file per session (written after every turn)
- `runs.jsonl`: one JSON line per event (run start, each tool call and result, run end with status,
  time and token counts). Rotates at 5 MB. Handy for debugging and for scoring changes.
- `memory/`: persistent notes (`global.md` and per-workspace hash files)
- `skills/`: optional global skills

Chat input history is in `~/.norbs_parrot_history`. Scheduled jobs also append a readable summary
to `norbs-parrot-runs.log` in the current directory.

## Scheduling

```toml
[[jobs]]
name      = "nightly-tests"
cron      = "0 0 2 * * *"      # 6 fields: sec min hour day-of-month month day-of-week
workspace = "/home/you/projects/app"
mode      = "plan"             # default; "auto" lets a job edit and commit on a branch
prompt    = "Run the test suite. Summarize failures. Do not modify files."
```

`norbs-parrot schedule` must stay running (tmux or a systemd user service). A job that is still
running when its next tick arrives is skipped.

## Safety model, honestly

| Protection | Where |
| --- | --- |
| File tools only touch the workspace (no `..`, absolute paths or symlink escapes) | `tools/sandbox.rs` |
| Only allowlisted programs, no shell; path arguments outside the workspace are refused | `tools/shell.rs` |
| Edits, commits and untrusted commands need approval (in `ask`) | `policy.rs` |
| Never commits or pushes on `main`/`master`; never commits `.env`, keys or credentials; leaves `__pycache__`, `node_modules` and similar out of commits | `tools/git.rs` |
| Repeating the same tool call 3 times stops the run | `ui.rs` |

**Limit to know about:** this is not an OS-level sandbox. A program you allow, such as `python3`
or `cargo test`, runs project code that can touch anything your user can. Only point the agent at
code you trust, keep `ask` mode on for anything else, and keep `allowed_commands` small. Container
or worktree isolation is on the roadmap.

## Layout

```
config.toml          settings, permission mode, trusted commands, jobs
src/main.rs          CLI (models / run / chat / schedule / eval / doctor / runs)
src/agent.rs         builds the Rig agent: models/profiles, system prompt, AGENTS.md, tools
src/profile.rs       model profiles, routing and escalation decision
src/redact.rs        secret registration and scrubbing for logs/sessions/errors
src/mcp.rs           MCP stdio/http client and DynamicTool mounting
src/memory.rs        persistent notes and prompt section
src/skills.rs        skill discovery and prompt section
src/doctor.rs        PASS/WARN/FAIL diagnostics
src/policy.rs        permission modes and approval prompts
src/ui.rs            terminal rendering (RunEvent consumer)
src/run.rs           event pipeline, streaming, loop guard, nudge, run logging
src/checkpoint.rs    per-run file snapshots and undo
src/isolate.rs       --isolate git worktrees, diff/accept/discard
src/eval.rs          eval tasks/checks, JSON reports, report comparison
src/chat.rs          interactive chat (slash commands, resume)
src/session.rs       saved sessions and history trimming
src/runlog.rs        JSONL run log, tolerant parsing, runs summary
src/scheduler.rs     cron runner
src/tools/           files, search, shell, git, sandbox, todo, web, memory, delegate
skills/              built-in starter skills
```

## Adding a tool

1. Implement `rig::tool::Tool` (see `src/tools/search.rs` for a read-only example, `files.rs` for one that edits).
2. If it changes state, call `policy.authorize(...)` first.
3. Report expected failures as `Ok(err("..."))` so the model can recover.
4. Register it in `src/agent.rs` and add unit tests beside it. Keep tool descriptions short: small models choose better from a small, clear toolset.

## Development

```bash
cargo test                      # unit tests, no model needed
cargo clippy --all-targets      # keep warning-free
scripts/smoke.sh                # mock-server golden/eval/isolate smoke test
scripts/smoke-p3.sh             # Phase 3 mock smoke test
```

## Troubleshooting

- **`error sending request`**: the server is not running, or `base_url` is wrong.
- **Model not found**: copy the exact id from `norbs-parrot models`.
- **Slow first reply**: the model is loading; later replies are faster. Lower the context length, or raise GPU offload in LM Studio.
- **Agent ignores tools or loops**: try another model, keep tasks small, `/clear` between tasks.
- **"dropped N old messages"**: the conversation hit `history_budget_chars`; raise it only if your context length allows.

## Roadmap

Container isolation, summarizing compaction, notifications for scheduled jobs.
