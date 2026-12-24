//! The interactive chat interface.

use crate::{
    agent,
    config::Config,
    policy::{Mode, Policy},
    run, session, ui,
    tools::todo,
};
use anyhow::Result;
use rig::completion::Message;
use rustyline::{error::ReadlineError, DefaultEditor};
use std::sync::Arc;

const HELP: [(&str, &str); 6] = [
    ("/help", "show this help"),
    ("/mode", "show or change the permission mode: /mode plan|ask|auto-edit|auto"),
    ("/todo", "show the current todo checklist"),
    ("/clear", "forget the conversation and todo list (start fresh)"),
    ("/tools", "list what the agent can do"),
    ("/exit", "quit (or press Ctrl-D)"),
];

/// Colored mode name: safer modes cool, riskier modes warm.
pub fn mode_label(mode: Mode) -> String {
    let code = match mode {
        Mode::Plan => "1;38;5;51",
        Mode::Ask => "1;38;5;226",
        Mode::AutoEdit => "1;38;5;214",
        Mode::Auto => "1;38;5;203",
    };
    ui::paint(code, mode.as_str())
}

pub async fn run(cfg: &Config, workspace: &str, mode: Mode, resume: bool) -> Result<()> {
    let workspace_key = std::fs::canonicalize(workspace)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| workspace.to_string());

    let policy = Arc::new(Policy::new(mode, true, cfg.agent.auto_approve_commands.clone()));

    let mut session_id = session::new_session_id();
    let mut history: Vec<Message> = Vec::new();
    let mut resumed = 0usize;
    let mut saved_todos = Vec::new();
    if resume {
        match session::load_latest(&workspace_key) {
            Ok(Some(loaded)) => {
                resumed = loaded.messages.len();
                session_id = loaded.id;
                history = loaded.messages;
                saved_todos = loaded.todos;
            }
            Ok(None) => {}
            Err(e) => println!("  {} {e}", ui::yellow("could not resume:")),
        }
    }
    let todo_store = todo::new_store(saved_todos);
    let mut agent = agent::build(cfg, workspace, policy.clone(), todo_store.clone())?;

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
    println!(
        "  {}   {}  {}",
        ui::paint("1;38;5;250", "mode     "),
        mode_label(mode),
        ui::dim(&format!("· {}", mode.describe()))
    );
    if let Some((name, _)) = agent::project_instructions(std::path::Path::new(&workspace_key)) {
        println!(
            "  {}   {}",
            ui::paint("1;38;5;250", "context  "),
            ui::paint("1;38;5;226", &format!("{name} loaded"))
        );
    }
    if resumed > 0 {
        println!(
            "  {}   {}",
            ui::paint("1;38;5;250", "session  "),
            ui::paint("1;38;5;226", &format!("resumed ({resumed} messages)"))
        );
    }
    println!("  {}", ui::dim("──────────────────────────────────────────────────"));
    println!(
        "  {}",
        ui::dim("type a task · /help · /mode · Ctrl-C stops a task · Ctrl-D quits")
    );
    println!();

    let history_file = std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".norbs_parrot_history"));
    let mut rl = DefaultEditor::new()?;
    if let Some(p) = &history_file {
        let _ = rl.load_history(p);
    }

    let prompt_raw = "❯ ";
    let prompt_styled = format!("{} ", ui::paint("1;38;5;51", "❯"));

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
                todo::clear(&todo_store);
                session_id = session::new_session_id();
                println!("  {}", ui::green("conversation cleared"));
                continue;
            }
            "/todo" => {
                let items = todo::snapshot(&todo_store);
                if items.is_empty() {
                    println!("  {}", ui::dim("no todo list yet"));
                } else {
                    for line in todo::render(&items).lines() {
                        println!("  {line}");
                    }
                }
                println!();
                continue;
            }
            "/tools" => {
                println!(
                    "  {}  {}",
                    ui::yellow("tools"),
                    ui::paint(
                        "1;38;5;51",
                        "read_file  list_dir  grep  glob  edit_file  write_file  run_command  git  todo_write"
                    )
                );
                println!(
                    "  {}  {}",
                    ui::yellow("allowed"),
                    cfg.agent.allowed_commands.join(", ")
                );
                println!(
                    "  {}  {}",
                    ui::yellow("trusted"),
                    cfg.agent.auto_approve_commands.join(", ")
                );
                continue;
            }
            l if l == "/mode" || l.starts_with("/mode ") => {
                let arg = l.trim_start_matches("/mode").trim();
                if arg.is_empty() {
                    for m in Mode::ALL {
                        let marker = if m == policy.mode() { "●" } else { " " };
                        println!(
                            "  {} {:<10} {}",
                            ui::paint("1;38;5;51", marker),
                            mode_label(m),
                            ui::dim(m.describe())
                        );
                    }
                } else {
                    match arg.parse::<Mode>() {
                        Ok(m) => {
                            policy.set_mode(m);
                            // The system prompt differs in plan mode, so rebuild the agent.
                            match agent::build(cfg, workspace, policy.clone(), todo_store.clone()) {
                                Ok(a) => agent = a,
                                Err(e) => println!("  {} {e}", ui::red("error:")),
                            }
                            println!("  mode is now {}  {}", mode_label(m), ui::dim(m.describe()));
                        }
                        Err(e) => println!("  {} {e}", ui::red("error:")),
                    }
                }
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

        let dropped = session::trim_history(&mut history, cfg.llm.history_budget_chars);
        if dropped > 0 {
            println!(
                "  {}",
                ui::dim(&format!("(dropped {dropped} old messages to fit the model's context; /clear starts fresh)"))
            );
        }

        println!();
        let meta = run::RunMeta {
            session: session_id.clone(),
            prompt: line.to_string(),
            workspace: workspace_key.clone(),
            mode: policy.mode().as_str().to_string(),
            model: cfg.llm.model.clone(),
            job: None,
        };
        let mut consumer = ui::UiConsumer::new();
        let opts = run::RunOptions {
            mode: policy.mode(),
            nudge_on_no_tools: cfg.agent.nudge_on_no_tools,
            max_turns: None,
        };
        match run::execute(&agent, line, history.clone(), &meta, &mut consumer, &opts).await {
            Ok(resp) => {
                history.extend(resp.messages.iter().cloned());
                let items = todo::snapshot(&todo_store);
                if let Err(e) = session::save(&session_id, &workspace_key, &cfg.llm.model, &history, &items) {
                    println!("  {}", ui::dim(&format!("(could not save session: {e})")));
                }
            }
            Err(e) if e.to_string() == "interrupted" || e.to_string() == "loop detected" => {}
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
