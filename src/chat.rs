//! The interactive chat interface.

use crate::{
    agent,
    checkpoint::CheckpointStore,
    config::Config,
    isolate::{self, Isolation},
    mcp::McpHub,
    memory, skills,
    policy::{Action, Mode, Policy},
    profile::ModelState,
    redact, run, runlog, session, ui,
    tools::todo,
};
use anyhow::Result;
use rig::completion::Message;
use rustyline::{error::ReadlineError, DefaultEditor};
use std::sync::Arc;

const HELP: &[(&str, &str)] = &[
    ("/help", "show this help"),
    ("/mode", "show or change the permission mode: /mode plan|ask|auto-edit|auto"),
    ("/model", "show profiles or switch: /model local|NAME"),
    ("/escalate", "switch to the configured remote escalation profile"),
    ("/mcp", "show MCP servers; /mcp reconnect NAME reconnects one"),
    ("/memory", "show memory notes; /memory edit opens them in $EDITOR"),
    ("/forget", "forget a workspace memory note: /forget N"),
    ("/skills", "list available skills"),
    ("/todo", "show the current todo checklist"),
    ("/undo", "/undo restores the last run's files; /undo <path> restores one file"),
    ("/diff", "show changes in the isolated worktree (with --isolate)"),
    ("/accept", "apply isolated changes to the original repo and clean up"),
    ("/discard", "throw away the isolated worktree and branch"),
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

pub async fn run(
    cfg: &Config,
    workspace: &str,
    mode: Mode,
    resume: bool,
    isolate: bool,
    profile: Option<&str>,
) -> Result<()> {
    let mut active_iso: Option<Isolation> = if isolate {
        Some(isolate::create(workspace)?)
    } else {
        None
    };
    let workspace_string = active_iso
        .as_ref()
        .map(|i| i.workdir.to_string_lossy().to_string())
        .unwrap_or_else(|| workspace.to_string());
    let workspace = workspace_string.as_str();
    let workspace_key = std::fs::canonicalize(workspace)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| workspace.to_string());

    let policy = Arc::new(Policy::new(mode, true, cfg.agent.auto_approve_commands.clone()));
    policy.set_web_allow(cfg.web.allow.clone(), cfg.web.allow_localhost);
    let mcp_hub = McpHub::connect_all(&cfg.mcp_servers, &policy).await;
    let model_state = Arc::new(ModelState::new(cfg, profile)?);
    let active_profile = model_state.active_profile();

    let mut session_id = session::new_session_id();
    let mut history: Vec<Message> = Vec::new();
    let mut resumed = 0usize;
    let mut saved_todos = Vec::new();
    let mut saved_checkpoints = Vec::new();
    if resume {
        match session::load_latest(&workspace_key) {
            Ok(Some(loaded)) => {
                resumed = loaded.messages.len();
                session_id = loaded.id;
                history = loaded.messages;
                saved_todos = loaded.todos;
                saved_checkpoints = loaded.checkpoints;
            }
            Ok(None) => {}
            Err(e) => println!("  {} {e}", ui::yellow("could not resume:")),
        }
    }
    let todo_store = todo::new_store(saved_todos);
    let checkpoints = CheckpointStore::new(std::path::Path::new(workspace));
    checkpoints.seed(saved_checkpoints);
    model_state.set_session(&session_id);
    let mut agent = agent::build(
        cfg,
        workspace,
        policy.clone(),
        todo_store.clone(),
        checkpoints.clone(),
        model_state.clone(),
        mcp_hub.tools(),
    )?;

    ui::banner();
    println!(
        "  {}   {}",
        ui::paint("1;38;5;250", "model    "),
        ui::paint("1;38;5;226", &active_profile.model)
    );
    println!(
        "  {}   {}  {}",
        ui::paint("1;38;5;250", "profile  "),
        ui::paint("1;38;5;226", &active_profile.name),
        ui::dim(if active_profile.remote { "remote" } else { "local" })
    );
    println!(
        "  {}   {}",
        ui::paint("1;38;5;250", "workspace"),
        ui::paint("1;38;5;226", workspace)
    );
    if let Some(iso) = &active_iso {
        println!(
            "  {}   {}",
            ui::paint("1;38;5;250", "isolated "),
            ui::paint("1;38;5;226", &format!("{} (original: {})", iso.branch, iso.repo_root.display()))
        );
    }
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
            l if l == "/undo" || l.starts_with("/undo ") => {
                let arg = l.trim_start_matches("/undo").trim();
                let result = if arg.is_empty() {
                    checkpoints.restore_last().map(|paths| paths.join(", "))
                } else {
                    checkpoints.restore_path(arg)
                };
                match result {
                    Ok(paths) => println!("  {} restored {paths}", ui::green("undo:")),
                    Err(e) => println!("  {} {e}", ui::red("error:")),
                }
                continue;
            }
            "/diff" => {
                if let Some(iso) = &active_iso {
                    match iso.diff(160) {
                        Ok(text) => {
                            for line in text.lines() {
                                println!("  {line}");
                            }
                        }
                        Err(e) => println!("  {} {e}", ui::red("error:")),
                    }
                } else {
                    println!("  {}", ui::dim("no isolated worktree (start chat with --isolate)"));
                }
                println!();
                continue;
            }
            "/accept" => {
                if let Some(iso) = &active_iso {
                    match iso.accept() {
                        Ok(msg) => {
                            println!("  {} {msg}", ui::green("accept:"));
                            active_iso = None;
                            break;
                        }
                        Err(e) => println!("  {} {e}", ui::red("error:")),
                    }
                } else {
                    println!("  {}", ui::dim("no isolated worktree (start chat with --isolate)"));
                }
                continue;
            }
            "/discard" => {
                if let Some(iso) = &active_iso {
                    match iso.discard() {
                        Ok(msg) => {
                            println!("  {} {msg}", ui::green("discard:"));
                            active_iso = None;
                            break;
                        }
                        Err(e) => println!("  {} {e}", ui::red("error:")),
                    }
                } else {
                    println!("  {}", ui::dim("no isolated worktree (start chat with --isolate)"));
                }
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
                        "read_file  list_dir  grep  glob  edit_file  write_file  run_command  git  todo_write  web_fetch  delegate  remember  use_skill"
                    )
                );
                let mcp_tools: Vec<String> = mcp_hub
                    .statuses()
                    .into_iter()
                    .flat_map(|s| s.tools)
                    .collect();
                if !mcp_tools.is_empty() {
                    println!(
                        "  {}  {}",
                        ui::yellow("mcp"),
                        ui::paint("1;38;5;51", &mcp_tools.join("  "))
                    );
                }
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
            l if l == "/mcp" || l.starts_with("/mcp ") => {
                let arg = l.trim_start_matches("/mcp").trim();
                if let Some(name) = arg.strip_prefix("reconnect ") {
                    let name = name.trim();
                    match mcp_hub.reconnect(name).await {
                        Ok(status) => {
                            let (state, detail) = match (&status.error, status.connected) {
                                (Some(e), _) => (ui::red("error"), redact::scrub_str(e)),
                                (None, true) => (ui::green("connected"), format!("{} tool(s)", status.tools.len())),
                                (None, false) => (ui::yellow("disabled"), String::new()),
                            };
                            match agent::build(
                                cfg,
                                workspace,
                                policy.clone(),
                                todo_store.clone(),
                                checkpoints.clone(),
                                model_state.clone(),
                                mcp_hub.tools(),
                            ) {
                                Ok(a) => agent = a,
                                Err(e) => println!("  {} {}", ui::red("error:"), redact::scrub_str(&e.to_string())),
                            }
                            println!("  {} {} {} {}", ui::yellow("mcp"), status.name, state, detail);
                        }
                        Err(e) => println!("  {} {}", ui::red("error:"), redact::scrub_str(&e)),
                    }
                } else if arg.is_empty() {
                    let statuses = mcp_hub.statuses();
                    if statuses.is_empty() {
                        println!("  {}", ui::dim("no MCP servers configured"));
                    }
                    for s in statuses {
                        let state = if !s.enabled {
                            ui::dim("disabled")
                        } else if s.connected {
                            ui::green("connected")
                        } else {
                            ui::red("failed")
                        };
                        println!(
                            "  {} {:<12} {:<6} {}  {}",
                            ui::yellow("mcp"),
                            s.name,
                            s.transport,
                            state,
                            match &s.error {
                                Some(e) => ui::dim(&redact::scrub_str(e)),
                                None => ui::dim(&format!("{} tool(s)", s.tools.len())),
                            }
                        );
                        for t in &s.tools {
                            println!("      {}", ui::dim(t));
                        }
                    }
                } else {
                    println!("  {}", ui::dim("usage: /mcp or /mcp reconnect NAME"));
                }
                continue;
            }
            l if l == "/memory" || l.starts_with("/memory ") => {
                let arg = l.trim_start_matches("/memory").trim();
                if arg == "edit" {
                    let path = memory::workspace_file(std::path::Path::new(&workspace_key));
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if !path.exists() {
                        let _ = std::fs::write(&path, "");
                    }
                    let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".into());
                    let parts = crate::tools::split_args(&editor).unwrap_or_else(|_| vec![editor.clone()]);
                    if parts.is_empty() {
                        println!("  {} EDITOR is not set", ui::red("error:"));
                    } else {
                        match std::process::Command::new(&parts[0])
                            .args(&parts[1..])
                            .arg(&path)
                            .status()
                        {
                            Ok(_) => println!("  {} {}", ui::green("memory:"), path.display()),
                            Err(e) => println!("  {} cannot run editor: {e}", ui::red("error:")),
                        }
                    }
                    continue;
                }
                let global = memory::read_notes(&memory::global_file());
                let local = memory::read_notes(&memory::workspace_file(std::path::Path::new(&workspace_key)));
                if global.is_empty() && local.is_empty() {
                    println!("  {}", ui::dim("no memory notes yet (use the remember tool)"));
                } else {
                    if !global.is_empty() {
                        println!("  {}", ui::yellow("global memory"));
                        for (i, note) in global.iter().enumerate() {
                            println!("    {:>2}. {}", i + 1, redact::scrub_str(note));
                        }
                    }
                    if !local.is_empty() {
                        println!("  {}", ui::yellow("workspace memory"));
                        for (i, note) in local.iter().enumerate() {
                            println!("    {:>2}. {}", i + 1, redact::scrub_str(note));
                        }
                    }
                }
                continue;
            }
            l if l == "/forget" || l.starts_with("/forget ") => {
                let arg = l.trim_start_matches("/forget").trim();
                match arg.parse::<usize>() {
                    Ok(n) if n > 0 => match memory::forget(std::path::Path::new(&workspace_key), n) {
                        Ok(msg) => println!("  {} {}", ui::green("memory:"), redact::scrub_str(&msg)),
                        Err(e) => println!("  {} {e}", ui::red("error:")),
                    },
                    _ => println!("  {}", ui::dim("usage: /forget N (see /memory)")),
                }
                continue;
            }
            "/skills" => {
                let found = skills::discover(std::path::Path::new(&workspace_key));
                println!(
                    "  {}  {}",
                    ui::yellow("skills"),
                    ui::dim("use_skill loads full instructions")
                );
                for skill in found {
                    println!(
                        "  {} {:<20} {}  {}",
                        ui::paint("1;38;5;51", "●"),
                        ui::paint("1;38;5;226", &skill.name),
                        redact::scrub_str(&skill.description),
                        ui::dim(&skill.source)
                    );
                }
                continue;
            }
            l if l == "/model" || l.starts_with("/model ") => {
                let arg = l.trim_start_matches("/model").trim();
                if arg.is_empty() {
                    let active_name = model_state.active_name();
                    for p in model_state.profiles() {
                        let marker = if p.name == active_name { "●" } else { " " };
                        let kind = if p.remote { "remote" } else { "local" };
                        println!(
                            "  {} {:<12} {:<24} {}",
                            ui::paint("1;38;5;51", marker),
                            ui::paint("1;38;5;226", &p.name),
                            ui::dim(&p.model),
                            ui::dim(kind)
                        );
                    }
                } else if model_state.profile(arg).is_none() {
                    println!(
                        "  {} unknown profile '{}' · try /model",
                        ui::red("error:"),
                        redact::scrub_str(arg)
                    );
                } else if arg != model_state.active_name() {
                    let target = model_state.profile(arg).expect("checked above");
                    let mut allowed = true;
                    if target.remote && !model_state.escalation_approved() {
                        match policy
                            .authorize(Action::Escalate { profile: target.name.clone() })
                            .await
                        {
                            Ok(()) => model_state.mark_escalation_approved(),
                            Err(reason) => {
                                allowed = false;
                                println!("  {} {}", ui::red("error:"), redact::scrub_str(&reason));
                            }
                        }
                    }
                    if allowed {
                        let from = model_state.active_name();
                        if let Err(e) = model_state.set_active(&target.name) {
                            println!("  {} {}", ui::red("error:"), redact::scrub_str(&e.to_string()));
                        } else {
                            match agent::build(
                                cfg,
                                workspace,
                                policy.clone(),
                                todo_store.clone(),
                                checkpoints.clone(),
                                model_state.clone(),
                                mcp_hub.tools(),
                            ) {
                                Ok(a) => {
                                    agent = a;
                                    runlog::event(
                                        "profile_switch",
                                        &session_id,
                                        serde_json::json!({
                                            "from": from,
                                            "profile": target.name,
                                            "model": target.model,
                                        }),
                                    );
                                    println!(
                                        "  profile is now {}  {}",
                                        ui::paint("1;38;5;226", &target.name),
                                        ui::dim(&target.model)
                                    );
                                }
                                Err(e) => {
                                    let _ = model_state.set_active(&from);
                                    println!("  {} {}", ui::red("error:"), redact::scrub_str(&e.to_string()));
                                }
                            }
                        }
                    }
                }
                continue;
            }
            "/escalate" => {
                let Some(target) = model_state
                    .escalation()
                    .profile
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                else {
                    println!("  {}", ui::dim("no [escalation] profile configured"));
                    continue;
                };
                if !model_state.escalation().has_trigger("manual") {
                    println!(
                        "  {} {}",
                        ui::red("error:"),
                        ui::dim("manual escalation is not enabled in [escalation] triggers")
                    );
                    continue;
                }
                if target == model_state.active_name() {
                    println!("  {}", ui::dim("already using the escalation profile"));
                    continue;
                }
                let mut allowed = !model_state.escalation_approved();
                if allowed {
                    match policy
                        .authorize(Action::Escalate { profile: target.to_string() })
                        .await
                    {
                        Ok(()) => model_state.mark_escalation_approved(),
                        Err(reason) => {
                            allowed = false;
                            println!("  {} {}", ui::red("error:"), redact::scrub_str(&reason));
                        }
                    }
                }
                if allowed {
                    let from = model_state.active_name();
                    if let Err(e) = model_state.set_active(target) {
                        println!("  {} {}", ui::red("error:"), redact::scrub_str(&e.to_string()));
                    } else if let Ok(a) = agent::build(
                        cfg,
                        workspace,
                        policy.clone(),
                        todo_store.clone(),
                        checkpoints.clone(),
                        model_state.clone(),
                        mcp_hub.tools(),
                    ) {
                        agent = a;
                        let model = model_state.active_profile().model;
                        runlog::event(
                            "escalation",
                            &session_id,
                            serde_json::json!({
                                "from": from,
                                "profile": target,
                                "model": model,
                                "trigger": "manual",
                            }),
                        );
                        println!(
                            "  escalated to {}  {}",
                            ui::paint("1;38;5;226", target),
                            ui::dim(&model)
                        );
                    } else {
                        let _ = model_state.set_active(&from);
                        println!("  {} could not rebuild agent for profile", ui::red("error:"));
                    }
                }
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
                            match agent::build(
                                cfg,
                                workspace,
                                policy.clone(),
                                todo_store.clone(),
                                checkpoints.clone(),
                                model_state.clone(),
                                mcp_hub.tools(),
                            ) {
                                Ok(a) => agent = a,
                                Err(e) => println!(
                                    "  {} {}",
                                    ui::red("error:"),
                                    redact::scrub_str(&e.to_string())
                                ),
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

        let history_budget = model_state.active_profile().history_budget_chars;
        let dropped = session::trim_history(&mut history, history_budget);
        if dropped > 0 {
            println!(
                "  {}",
                ui::dim(&format!("(dropped {dropped} old messages to fit the model's context; /clear starts fresh)"))
            );
        }

        println!();
        let active_now = model_state.active_profile();
        let meta = run::RunMeta {
            session: session_id.clone(),
            prompt: line.to_string(),
            workspace: workspace_key.clone(),
            mode: policy.mode().as_str().to_string(),
            model: active_now.model.clone(),
            profile: active_now.name.clone(),
            job: None,
            parent: None,
        };
        let mut consumer = ui::UiConsumer::new(active_now.name.clone());
        let opts = run::RunOptions {
            mode: policy.mode(),
            nudge_on_no_tools: cfg.agent.nudge_on_no_tools,
            max_turns: None,
            checkpoints: Some(checkpoints.clone()),
            model_state: Some(model_state.clone()),
        };
        match run::execute(&agent, line, history.clone(), &meta, &mut consumer, &opts).await {
            Ok(resp) => {
                history.extend(resp.messages.iter().cloned());
                let items = todo::snapshot(&todo_store);
                let ckpts = checkpoints.entries();
                if let Err(e) = session::save(
                    &session_id,
                    &workspace_key,
                    &model_state.active_profile().model,
                    &history,
                    &items,
                    &ckpts,
                ) {
                    println!("  {}", ui::dim(&format!("(could not save session: {e})")));
                }
            }
            Err(e) if e.to_string() == "interrupted" || e.to_string() == "loop detected" => {}
            Err(e) => println!(
                "\n  {} {}",
                ui::red("error:"),
                redact::scrub_str(&e.to_string())
            ),
        }
        println!();
    }

    if let Some(p) = &history_file {
        let _ = rl.save_history(p);
    }
    if let Some(iso) = &active_iso {
        println!();
        for line in iso.instructions().lines() {
            println!("  {line}");
        }
    }
    mcp_hub.close_all().await;
    println!("  {}", ui::dim("bye"));
    Ok(())
}
