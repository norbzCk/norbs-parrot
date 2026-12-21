# devagent

A local developer-automation agent built with [Rig](https://rig.rs) (Rust).
It talks to a model running in LM Studio and can read/write files, run tests,
use git, and run tasks on a cron schedule, all inside one workspace folder.

## 1. Requirements

- Rust 1.97 or newer (`rustup update stable`; check with `rustc --version`)
- LM Studio with a tool-capable model downloaded (Gemma 4 E4B or Qwen3 4B Instruct 2507)
- git

## 2. Start the model server

In LM Studio: load the model, open the **Developer** tab, start the local server
(default `http://localhost:1234`). In the model's load settings, raise the
**context length** (8192 or more) so test output fits.

## 3. Configure

Edit `config.toml`:

- `[llm] model`: run `cargo run -- models` and paste one of the printed ids.
- `[agent] workspace`: the repo the agent works in (the agent cannot leave it).
- `[agent] allowed_commands`: programs the agent may run.
- `[[jobs]]`: scheduled tasks (see below).

## 4. Use it

```bash
cargo run -- models                                   # check the connection, list model ids
cargo run -- run "write unit tests for src/auth.py"   # one task, watched live, then exit
cargo run -- chat                                     # interactive interface (recommended)
cargo run -- schedule                                 # run the cron jobs
cargo run -- -c other.toml run "..." -w ~/projects/x  # other config / workspace
cargo test                                            # sandbox tests
```

Build once for speed: `cargo build --release`, then use `./target/release/devagent`.

## The interface

Both `run` and `chat` stream the agent's work live: its text as it is written,
each tool call (`▶ run_command  cargo test`), and the start of each result
(`✓` ok, `✗` error), followed by a summary line with time, tool calls and tokens.

`chat` keeps the conversation going between tasks and adds:

| Key / command | Effect |
| --- | --- |
| `Ctrl-C` | stop the running task, stay in the chat |
| `Ctrl-D` or `/exit` | quit |
| `/clear` | forget the conversation (frees model context) |
| `/tools`, `/help` | list tools, show help |
| Up / Down | recall earlier prompts (saved in `~/.devagent_history`) |

Set `NO_COLOR=1` to turn colors off.

## 5. Scheduling

Cron expressions have **6 fields**: `sec min hour day-of-month month day-of-week`.

```toml
[[jobs]]
name      = "nightly-tests"
cron      = "0 0 2 * * *"      # every day at 02:00:00
workspace = "/home/you/projects/soko-link"
prompt    = "Run the test suite. Summarize failures. Do not modify files."
```

`devagent schedule` must stay running (use `tmux`, or a systemd user service).
Each result is printed and appended to `devagent-runs.log`.

## Safety model

| Rule | Where |
| --- | --- |
| Files only inside the workspace (no `..`, absolute paths, or symlink escapes) | `tools/sandbox.rs` |
| Only allowlisted programs, no shell, 180 s timeout | `tools/shell.rs` |
| Never commits or pushes on `main`/`master` | `tools/git.rs` |
| `git push` needs you to type `y`; disabled in scheduled runs | `tools/git.rs` |

Note: `cargo test`, `npm test` and similar run project code, so only point the
agent at repos you trust.

## Layout

```
config.toml          settings and jobs
src/main.rs          CLI (models / run / chat / schedule)
src/config.rs        config structs
src/ui.rs            live rendering of the agent run
src/chat.rs          interactive chat interface
src/agent.rs         builds the Rig agent: model, system prompt, tools
src/scheduler.rs     cron runner
src/tools/           read_file, write_file, list_dir, run_command, git
```

## Adding a tool

1. Create a struct that implements `rig::tool::Tool` (see `tools/files.rs`).
2. Register it in `src/agent.rs` with `.tool(MyTool { .. })`.
3. Keep tool descriptions short and specific; small models pick tools better when there are few.

## Troubleshooting

- **`error sending request`**: the LM Studio server is not running, or `base_url` is wrong.
- **Model not found**: copy the exact id from `devagent models`.
- **Agent ignores tools or loops**: try the other model, lower `temperature`, give a smaller task, or raise context length.
- **Hit the turn limit**: raise `max_turns`, or split the task.
