mod agent;
mod chat;
mod config;
mod policy;
mod runlog;
mod scheduler;
mod session;
mod tools;
mod ui;

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use config::Config;
use policy::{Mode, Policy};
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
    },
    /// Run the cron jobs from the config file
    Schedule,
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
        Command::Run { task, workspace, mode } => {
            let ws = workspace.unwrap_or_else(|| cfg.agent.workspace.clone());
            let mode = resolve_mode(&cfg, mode)?;
            let policy = Arc::new(Policy::new(mode, true, cfg.agent.auto_approve_commands.clone()));
            let agent = agent::build(&cfg, &ws, policy)?;
            ui::banner();
            println!(
                "  {}  {}     {}  {}     {}  {}",
                ui::paint("1;38;5;51", "model"),
                ui::paint("1;38;5;226", &cfg.llm.model),
                ui::paint("1;38;5;51", "workspace"),
                ui::paint("1;38;5;226", &ws),
                ui::paint("1;38;5;51", "mode"),
                chat::mode_label(mode)
            );
            println!(
                "  {}  {}\n",
                ui::paint("1;38;5;51", "task"),
                ui::paint("1;38;5;250", &task)
            );
            let meta = ui::RunMeta {
                session: session::new_session_id(),
                prompt: task.clone(),
                workspace: std::fs::canonicalize(&ws)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| ws.clone()),
                mode: mode.as_str().to_string(),
                model: cfg.llm.model.clone(),
            };
            if let Err(e) = ui::drive(agent.prompt(task.as_str()), &meta).await {
                if e.to_string() != "interrupted" && e.to_string() != "loop detected" {
                    eprintln!("{} {e}", ui::red("error:"));
                }
                std::process::exit(1);
            }
        }
        Command::Chat { workspace, mode, resume } => {
            let ws = workspace.unwrap_or_else(|| cfg.agent.workspace.clone());
            let mode = resolve_mode(&cfg, mode)?;
            chat::run(&cfg, &ws, mode, resume).await?;
        }
        Command::Schedule => scheduler::run(cfg).await?,
    }
    Ok(())
}
