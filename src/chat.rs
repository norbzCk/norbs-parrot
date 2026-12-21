//! The interactive chat interface.

use crate::{agent, config::Config, ui};
use anyhow::Result;
use rig::completion::Message;
use rustyline::{error::ReadlineError, DefaultEditor};

const HELP: [(&str, &str); 4] = [
    ("/help", "show this help"),
    ("/clear", "forget the conversation (start fresh, saves model context)"),
    ("/tools", "list what the agent can do"),
    ("/exit", "quit (or press Ctrl-D)"),
];

pub async fn run(cfg: &Config, workspace: &str) -> Result<()> {
    let agent = agent::build(cfg, workspace, true)?;

    ui::banner();
    println!(
        "  {}   {}",
        ui::paint("1;38;5;250", "model    "),
        ui::paint("1;38;5;226", &cfg.llm.model)
    );
    println!(
        "  {}   {}",
        ui::paint("1;38;5;250", "workspace"),
        ui::paint("1;38;5;226", workspace)
    );
    println!("  {}", ui::dim("──────────────────────────────────────────────────"));
    println!(
        "  {}",
        ui::dim("type a task · /help · Ctrl-C stops a task · Ctrl-D quits")
    );
    println!();

    let history_file = std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".devagent_history"));
    let mut rl = DefaultEditor::new()?;
    if let Some(p) = &history_file {
        let _ = rl.load_history(p);
    }

    let prompt_raw = "❯ ";
    let prompt_styled = format!("{} ", ui::paint("1;38;5;51", "❯"));
    let mut history: Vec<Message> = Vec::new();

    loop {
        let line = match rl.readline(&(prompt_raw, prompt_styled.as_str())) {
            Ok(l) => l,
            Err(ReadlineError::Interrupted) => {
                println!("{}", ui::dim("(Ctrl-D or /exit to quit)"));
                continue;
            }
            Err(ReadlineError::Eof) => break,
            Err(e) => return Err(e.into()),
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let _ = rl.add_history_entry(line);

        match line {
            "/exit" | "/quit" | "exit" | "quit" => break,
            "/help" | "/?" => {
                for (cmd, desc) in HELP {
                    println!("  {}  {}", ui::paint("1;38;5;226", &format!("{cmd:<8}")), desc);
                }
                println!();
                println!(
                    "  {}",
                    ui::dim("Ctrl-C while the agent is working stops the current task.")
                );
                println!("  {}", ui::dim("Up/Down arrows recall earlier prompts."));
                continue;
            }
            "/clear" => {
                history.clear();
                println!("  {}", ui::green("conversation cleared"));
                continue;
            }
            "/tools" => {
                println!(
                    "  {}  {}",
                    ui::yellow("tools"),
                    ui::paint("1;38;5;51", "read_file  write_file  list_dir  run_command  git")
                );
                println!(
                    "  {}  {}",
                    ui::yellow("allowed"),
                    cfg.agent.allowed_commands.join(", ")
                );
                continue;
            }
            l if l.starts_with('/') => {
                println!(
                    "  {} {}",
                    ui::red("unknown command"),
                    ui::dim("· try /help")
                );
                continue;
            }
            _ => {}
        }

        println!();
        match ui::drive(agent.prompt(line).history(history.clone())).await {
            Ok(resp) => history.extend(resp.messages().iter().cloned()),
            Err(e) if e.to_string() == "interrupted" => {}
            Err(e) => println!("\n  {} {e}", ui::red("error:")),
        }
        println!();
    }

    if let Some(p) = &history_file {
        let _ = rl.save_history(p);
    }
    println!("  {}", ui::dim("bye"));
    Ok(())
}
