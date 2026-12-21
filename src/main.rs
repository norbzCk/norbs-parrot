mod agent;
mod chat;
mod config;
mod scheduler;
mod tools;
mod ui;

use anyhow::Result;
use clap::{Parser, Subcommand};
use config::Config;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "devagent", about = "A local dev-automation agent built with Rig")]
struct Cli {
    /// Path to the config file (default: ./config.toml, then ~/.config/devagent/config.toml)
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
    },
    /// Interactive chat session with the agent
    Chat {
        #[arg(short, long)]
        workspace: Option<String>,
    },
    /// Run the cron jobs from the config file
    Schedule,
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
                std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join(".config/devagent/config.toml"))
                    .filter(|p| p.exists())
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
        Command::Run { task, workspace } => {
            let ws = workspace.unwrap_or_else(|| cfg.agent.workspace.clone());
            let agent = agent::build(&cfg, &ws, true)?;
            ui::banner();
            println!(
                "  {}  {}     {}  {}",
                ui::paint("1;38;5;51", "model"),
                ui::paint("1;38;5;226", &cfg.llm.model),
                ui::paint("1;38;5;51", "workspace"),
                ui::paint("1;38;5;226", &ws)
            );
            println!(
                "  {}  {}\n",
                ui::paint("1;38;5;51", "task"),
                ui::paint("1;38;5;250", &task)
            );
            if let Err(e) = ui::drive(agent.prompt(task.as_str())).await {
                if e.to_string() != "interrupted" {
                    eprintln!("{} {e}", ui::red("error:"));
                }
                std::process::exit(1);
            }
        }
        Command::Chat { workspace } => {
            let ws = workspace.unwrap_or_else(|| cfg.agent.workspace.clone());
            chat::run(&cfg, &ws).await?;
        }
        Command::Schedule => scheduler::run(cfg).await?,
    }
    Ok(())
}
