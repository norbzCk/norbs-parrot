mod agent;
mod chat;
mod checkpoint;
mod config;
mod delivery;
mod doctor;
mod eval;
mod gateway;
mod isolate;
mod mcp;
mod memory;
mod skills;
mod policy;
mod profile;
mod redact;
mod run;
mod runlog;
mod scheduler;
mod session;
mod tools;
mod tui;
mod ui;

use anyhow::{anyhow, Result};
use clap::{Args, Parser, Subcommand};
use config::Config;
use policy::{Mode, Policy};
use profile::ModelState;
use std::{path::PathBuf, sync::Arc};

#[derive(Parser)]
#[command(name = "norbs-parrot", about = "A local coding agent built with Rig")]
struct Cli {
    /// Path to the config file (default: ./config.toml, then ~/.config/norbs-parrot/config.toml,
    /// then ~/.config/devagent/config.toml)
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List the models the LLM server exposes (use to find the right `model` id)
    Models,
    /// Run one task and exit
    Run {
        /// What the agent should do
        task: String,
        /// Override the workspace folder from the config
        #[arg(short, long)]
        workspace: Option<String>,
        /// Permission mode: plan, ask, auto-edit or auto (default from config)
        #[arg(short, long)]
        mode: Option<String>,
        /// Run in an isolated git worktree under ~/.agent-sandbox/ (original tree untouched)
        #[arg(long)]
        isolate: bool,
        /// Model profile to use (default from config `default_profile`)
        #[arg(long)]
        profile: Option<String>,
    },
    /// Interactive chat session with the agent
    Chat {
        #[arg(short, long)]
        workspace: Option<String>,
        /// Permission mode: plan, ask, auto-edit or auto (default from config)
        #[arg(short, long)]
        mode: Option<String>,
        /// Continue the most recent conversation in this workspace
        #[arg(short, long)]
        resume: bool,
        /// Run in an isolated git worktree under ~/.agent-sandbox/ (review with /diff, /accept, /discard)
        #[arg(long)]
        isolate: bool,
        /// Model profile to use (default from config `default_profile`)
        #[arg(long)]
        profile: Option<String>,
    },
    /// Full-screen terminal UI (plan/auto modes; use `chat` for approvals)
    Tui {
        #[arg(short, long)]
        workspace: Option<String>,
        /// Permission mode: plan or auto (default from config; ask/auto-edit fall back to plan)
        #[arg(short, long)]
        mode: Option<String>,
        /// Model profile to use (default from config `default_profile`)
        #[arg(long)]
        profile: Option<String>,
    },
    /// Run the cron jobs from the config file
    Schedule {
        /// Run each configured job once and exit (useful for tests or manual runs)
        #[arg(long)]
        once: bool,
    },
    /// Run scripted evaluation tasks against a model
    Eval {
        #[command(subcommand)]
        command: Option<EvalCommand>,
        #[command(flatten)]
        args: EvalArgs,
    },
    /// Run the authenticated HTTP/Telegram messaging gateway
    Gateway,
    /// Check config, server, model, tool calling, git, workspace and MCP
    Doctor {
        /// Machine-readable JSON report
        #[arg(long)]
        json: bool,
    },
    /// List recent runs, or show the events of one run/session
    Runs {
        #[command(subcommand)]
        command: Option<RunsCommand>,
    },
}

#[derive(Args, Debug)]
struct EvalArgs {
    /// Directory containing task folders (default: ./evals)
    #[arg(default_value = "evals")]
    suite: PathBuf,
    /// Run only one task by folder name
    #[arg(long)]
    task: Option<String>,
    /// Write the JSON report under the data dir
    #[arg(long)]
    json: bool,
    /// Model profile to use (default from config `default_profile`)
    #[arg(long)]
    profile: Option<String>,
}

#[derive(Subcommand, Debug)]
enum EvalCommand {
    /// Compare two saved eval JSON reports
    Compare { first: PathBuf, second: PathBuf },
}

#[derive(Subcommand, Debug)]
enum RunsCommand {
    /// Show tool calls and results for one session id
    Show { session: String },
}

/// CLI flag wins over the config file.
fn resolve_mode(cfg: &Config, flag: Option<String>) -> Result<Mode> {
    flag.as_deref()
        .unwrap_or(&cfg.agent.mode)
        .parse::<Mode>()
        .map_err(|e| anyhow!(e))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = match cli.config {
        Some(p) => p,
        None => {
            let local = PathBuf::from("config.toml");
            if local.exists() {
                local
            } else {
                let home = std::env::var_os("HOME").map(PathBuf::from);
                [".config/norbs-parrot/config.toml", ".config/devagent/config.toml"]
                    .iter()
                    .filter_map(|rel| home.as_ref().map(|h| h.join(rel)))
                    .find(|p| p.exists())
                    .unwrap_or(local)
            }
        }
    };
    if let Command::Doctor { json } = &cli.command {
        let cfg_result = Config::load(&config_path);
        let failed = doctor::run(&config_path, cfg_result, *json).await?;
        if failed {
            std::process::exit(1);
        }
        return Ok(());
    }
    let cfg = Config::load(&config_path)?;

    match cli.command {
        Command::Models => {
            let models = agent::client(&cfg.llm).list_models().await?;
            println!(
                "  {} {}",
                ui::paint("1;38;5;51", "models"),
                ui::paint("1;38;5;226", &cfg.llm.base_url)
            );
            for m in models.data {
                println!(
                    "  {} {}",
                    ui::paint("38;5;141", "●"),
                    ui::paint("1;38;5;226", &m.id)
                );
            }
            println!(
                "\n  {}",
                ui::dim("Put one of these ids in `model` in your config file.")
            );
        }
        Command::Run { task, workspace, mode, isolate, profile } => {
            let requested_ws = config::expand_tilde(&workspace.unwrap_or_else(|| cfg.agent.workspace.clone()));
            let space = if isolate || cfg.agent.isolate {
                Some(isolate::create(&requested_ws)?)
            } else {
                None
            };
            let ws = space
                .as_ref()
                .map(|i| i.workdir.to_string_lossy().to_string())
                .unwrap_or(requested_ws);
            let mode = resolve_mode(&cfg, mode)?;
            let model_state = Arc::new(ModelState::new(&cfg, profile.as_deref())?);
            let active = model_state.active_profile();
            let policy = Arc::new(Policy::new(mode, true, cfg.agent.auto_approve_commands.clone()));
            policy.set_web_allow(cfg.web.allow.clone(), cfg.web.allow_localhost);
            let checkpoints = checkpoint::CheckpointStore::new(std::path::Path::new(&ws));
            let mcp_hub = mcp::McpHub::connect_all(&cfg.mcp_servers, &policy).await;
            let agent = agent::build(
                &cfg,
                &ws,
                policy,
                tools::todo::new_store(Vec::new()),
                checkpoints.clone(),
                model_state.clone(),
                mcp_hub.tools(),
            )?;
            ui::banner();
            println!(
                "  {}  {}     {}  {}     {}  {}",
                ui::paint("1;38;5;51", "model"),
                ui::paint("1;38;5;226", &active.model),
                ui::paint("1;38;5;51", "workspace"),
                ui::paint("1;38;5;226", &ws),
                ui::paint("1;38;5;51", "mode"),
                chat::mode_label(mode)
            );
            println!(
                "  {}  {}     {}  {}",
                ui::paint("1;38;5;51", "profile"),
                ui::paint("1;38;5;226", &active.name),
                ui::paint("1;38;5;51", "remote "),
                ui::paint("1;38;5;226", if active.remote { "yes" } else { "no" })
            );
            println!(
                "  {}  {}\n",
                ui::paint("1;38;5;51", "task"),
                ui::paint("1;38;5;250", &task)
            );
            let meta = run::RunMeta {
                session: session::new_session_id(),
                prompt: task.clone(),
                workspace: std::fs::canonicalize(&ws)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| ws.clone()),
                mode: mode.as_str().to_string(),
                model: active.model.clone(),
                profile: active.name.clone(),
                job: None,
                parent: None,
            };
            let mut consumer = ui::UiConsumer::new(active.name.clone());
            let opts = run::RunOptions {
                mode,
                nudge_on_no_tools: cfg.agent.nudge_on_no_tools,
                max_turns: None,
                checkpoints: Some(checkpoints),
                model_state: Some(model_state),
            };
            let mut exit_code = 0;
            if let Err(e) = run::execute(&agent, &task, Vec::new(), &meta, &mut consumer, &opts).await {
                if e.to_string() != "interrupted" && e.to_string() != "loop detected" {
                    eprintln!("{} {}", ui::red("error:"), redact::scrub_str(&e.to_string()));
                }
                exit_code = 1;
            }
            mcp_hub.close_all().await;
            if let Some(iso) = &space {
                println!("\n  {}", iso.instructions().replace('\n', "\n  "));
            }
            if exit_code != 0 {
                std::process::exit(exit_code);
            }
        }
        Command::Chat { workspace, mode, resume, isolate, profile } => {
            let ws = config::expand_tilde(&workspace.unwrap_or_else(|| cfg.agent.workspace.clone()));
            let mode = resolve_mode(&cfg, mode)?;
            chat::run(
                &cfg,
                &ws,
                mode,
                resume,
                isolate || cfg.agent.isolate,
                profile.as_deref(),
            )
            .await?;
        }
        Command::Tui { workspace, mode, profile } => {
            let ws = config::expand_tilde(&workspace.unwrap_or_else(|| cfg.agent.workspace.clone()));
            let mode = resolve_mode(&cfg, mode)?;
            tui::run(cfg, &ws, mode, profile.as_deref()).await?;
        }
        Command::Schedule { once } => scheduler::run(cfg, once).await?,
        Command::Gateway => gateway::run(cfg).await?,
        Command::Eval { command, args } => {
            if let Some(EvalCommand::Compare { first, second }) = command {
                let load = |p: &PathBuf| -> Result<eval::EvalReport> {
                    let text = std::fs::read_to_string(p)?;
                    Ok(serde_json::from_str(&text)?)
                };
                let diffs = eval::compare_reports(&load(&first)?, &load(&second)?);
                if diffs.is_empty() {
                    println!("  {}", ui::dim("no differences"));
                } else {
                    for d in diffs {
                        println!("  {d}");
                    }
                }
            } else {
                let report = eval::run_suite(&cfg, &args.suite, args.task.as_deref(), args.profile.as_deref()).await?;
                for t in &report.tasks {
                    let mark = if t.passed { ui::paint("1;38;5;46", "PASS") } else { ui::red("FAIL") };
                    println!(
                        "  {mark} {}  turns={} tools={} tokens={}/{} {:.1}s",
                        t.name, t.turns, t.tool_calls, t.tokens_in, t.tokens_out, t.secs
                    );
                    for f in &t.failures {
                        println!("       {}", ui::dim(f));
                    }
                }
                let passed = report.tasks.iter().filter(|t| t.passed).count();
                println!("  {passed}/{} tasks passed", report.tasks.len());
                if args.json {
                    let path = eval::save_report(&report)?;
                    println!("  report: {}", path.display());
                }
                if !report.all_passed() {
                    std::process::exit(1);
                }
            }
        }
        Command::Doctor { .. } => unreachable!("handled before config load"),
        Command::Runs { command } => {
            let events = runlog::read_events(&runlog::log_path());
            match command {
                None => {
                    let mut rows = runlog::summarize(&events);
                    rows.sort_by_key(|a| std::cmp::Reverse(a.ts));
                    rows.truncate(20);
                    if rows.is_empty() {
                        println!("  {}", ui::dim("no runs recorded yet"));
                    } else {
                        for r in rows {
                            println!(
                                "  {}  {:<11} {:<9} tools={:<2} {:.1}s  {}  {}",
                                runlog::format_time(r.ts),
                                ui::paint("38;5;141", &r.status),
                                r.mode,
                                r.tool_calls,
                                r.secs,
                                ui::dim(&r.session),
                                r.prompt.chars().take(70).collect::<String>()
                            );
                        }
                    }
                }
                Some(RunsCommand::Show { session }) => {
                    let evs = runlog::events_for_session(&events, &session);
                    if evs.is_empty() {
                        eprintln!("{} no run log events for session {session}", ui::red("error:"));
                        std::process::exit(1);
                    }
                    for ev in &evs {
                        if let Some(line) = runlog::show_event(ev) {
                            println!("  {line}");
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
