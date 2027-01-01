//! Optional full-screen terminal UI (`norbs-parrot tui`), built on ratatui.
//!
//! TUI runs use unattended policy so approval prompts can never steal the
//! terminal: only `plan` and `auto` are supported. Use interactive `chat` for
//! `ask` and `auto-edit` approval workflows.

use crate::{
    agent,
    checkpoint::CheckpointStore,
    config::Config,
    mcp::McpHub,
    policy::{Mode, Policy},
    profile::ModelState,
    redact, run, session,
    tools::todo,
};
use anyhow::Result;
use crossterm::{
    event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use futures::StreamExt;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph},
    Frame, Terminal,
};
use rig::completion::Message;
use serde_json::{Map, Value};
use std::{
    io::{self, IsTerminal, Stdout},
    path::Path,
    sync::Arc,
};
use tokio::{sync::mpsc, task::JoinHandle};

const MAX_INPUT_CHARS: usize = 8_000;
const MAX_TOOL_PREVIEW_CHARS: usize = 160;
const MAX_TRANSCRIPT_ENTRIES: usize = 400;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
    Tool,
    System,
    Error,
    Reasoning,
}

struct Entry {
    role: Role,
    text: String,
}

enum TuiMsg {
    Delta(String),
    Reasoning(String),
    ToolStarted(String),
    ToolFinished(String),
    Warning(String),
    ProfileChanged {
        profile: String,
        model: String,
    },
    Completed {
        messages: Vec<Message>,
        tool_calls: usize,
        tokens_in: u64,
        tokens_out: u64,
        turns: usize,
    },
    Failed(String),
}

struct TuiConsumer {
    tx: mpsc::UnboundedSender<TuiMsg>,
    streamed: bool,
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn format_tool_call(name: &str, args: &Map<String, Value>) -> String {
    let args = serde_json::to_string(args).unwrap_or_default();
    format!("{name} {}", clip(&args, MAX_TOOL_PREVIEW_CHARS))
}

fn short_tool_result(name: &str, ok: bool, text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mark = if ok { "ok" } else { "failed" };
    format!("{name} [{mark}]: {}", clip(&flat, MAX_TOOL_PREVIEW_CHARS))
}

impl run::RunConsumer for TuiConsumer {
    fn on_event(&mut self, event: &run::RunEvent) {
        match event {
            run::RunEvent::TextDelta(text) => {
                self.streamed = true;
                let _ = self.tx.send(TuiMsg::Delta(text.clone()));
            }
            run::RunEvent::ReasoningDelta(text) => {
                let _ = self.tx.send(TuiMsg::Reasoning(text.clone()));
            }
            run::RunEvent::ToolStarted { name, args } => {
                let _ = self
                    .tx
                    .send(TuiMsg::ToolStarted(format_tool_call(name, args)));
            }
            run::RunEvent::ToolFinished { name, ok, text } => {
                let _ = self
                    .tx
                    .send(TuiMsg::ToolFinished(short_tool_result(name, *ok, text)));
            }
            run::RunEvent::Warning(warning) => {
                let _ = self.tx.send(TuiMsg::Warning(redact::scrub_str(warning)));
            }
            run::RunEvent::ProfileChanged { profile, model } => {
                let _ = self.tx.send(TuiMsg::ProfileChanged {
                    profile: profile.clone(),
                    model: model.clone(),
                });
            }
            run::RunEvent::Final { output, .. } if !self.streamed && !output.trim().is_empty() => {
                let _ = self.tx.send(TuiMsg::Delta(output.clone()));
            }
            _ => {}
        }
    }
}

fn tui_start_mode(requested: Mode) -> (Mode, bool) {
    match requested {
        Mode::Plan | Mode::Auto => (requested, false),
        Mode::Ask | Mode::AutoEdit => (Mode::Plan, true),
    }
}

struct TuiApp {
    cfg: Config,
    workspace: String,
    workspace_key: String,
    mode: Mode,
    profile: Option<String>,
    profile_label: String,
    model_label: String,
    session_id: String,
    history: Vec<Message>,
    todo_store: todo::TodoStore,
    entries: Vec<Entry>,
    input: String,
    running: bool,
    status: String,
    scroll: u16,
    auto_scroll: bool,
    page_height: u16,
    in_assistant: bool,
    in_reasoning: bool,
    quit: bool,
    run_handle: Option<JoinHandle<()>>,
}

enum KeyAction {
    Done,
    Quit,
    Start(String),
}

impl TuiApp {
    fn new(
        cfg: Config,
        workspace: &str,
        requested_mode: Mode,
        profile: Option<&str>,
    ) -> Result<Self> {
        let workspace = crate::config::expand_tilde(workspace);
        let workspace_key = std::fs::canonicalize(&workspace)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| workspace.clone());
        let model_state = ModelState::new(&cfg, profile)?;
        let active = model_state.active_profile();
        let (mode, adjusted) = tui_start_mode(requested_mode);
        let mut app = Self {
            cfg,
            workspace,
            workspace_key,
            mode,
            profile: profile.map(str::to_string),
            profile_label: active.name.clone(),
            model_label: active.model.clone(),
            session_id: session::new_session_id(),
            history: Vec::new(),
            todo_store: todo::new_store(Vec::new()),
            entries: Vec::new(),
            input: String::new(),
            running: false,
            status: "ready".into(),
            scroll: 0,
            auto_scroll: true,
            page_height: 10,
            in_assistant: false,
            in_reasoning: false,
            quit: false,
            run_handle: None,
        };
        if adjusted {
            app.push_entry(
                Role::System,
                "TUI supports plan and auto modes only; started in plan. Use /mode auto for full access, or `chat` for approval prompts.".into(),
            );
        }
        app.push_entry(
            Role::System,
            "Type a request and press Enter. /help lists commands; PgUp/PgDn scrolls; Ctrl-C quits.".into(),
        );
        Ok(app)
    }

    fn run_handle_take(&mut self) -> Option<JoinHandle<()>> {
        self.run_handle.take()
    }

    fn run_handle_set(&mut self, handle: JoinHandle<()>) {
        if let Some(old) = self.run_handle.replace(handle) {
            old.abort();
        }
    }

    fn push_entry(&mut self, role: Role, text: String) {
        if self.entries.len() >= MAX_TRANSCRIPT_ENTRIES {
            self.entries
                .drain(0..self.entries.len() - MAX_TRANSCRIPT_ENTRIES / 2);
        }
        self.entries.push(Entry { role, text });
    }

    fn system(&mut self, text: impl Into<String>) {
        self.in_assistant = false;
        self.in_reasoning = false;
        self.push_entry(Role::System, text.into());
    }

    fn error(&mut self, text: impl Into<String>) {
        self.in_assistant = false;
        self.in_reasoning = false;
        self.push_entry(Role::Error, text.into());
    }

    fn append_delta(&mut self, text: &str) {
        self.in_reasoning = false;
        if let Some(last) = self.entries.last_mut() {
            if last.role == Role::Assistant && self.in_assistant {
                last.text.push_str(text);
                return;
            }
        }
        self.push_entry(Role::Assistant, text.to_string());
        self.in_assistant = true;
    }

    fn append_reasoning(&mut self, text: &str) {
        self.in_assistant = false;
        if let Some(last) = self.entries.last_mut() {
            if last.role == Role::Reasoning && self.in_reasoning {
                last.text.push_str(text);
                return;
            }
        }
        self.push_entry(Role::Reasoning, text.to_string());
        self.in_reasoning = true;
    }

    fn handle_slash(&mut self, line: &str) {
        if line == "/help" {
            self.system(
                "Commands: /help, /clear (or /new), /mode [plan|auto], /model [NAME], /exit. \
                 TUI runs are unattended; push and remote escalation are disabled. Use chat for ask/auto-edit approvals."
                    .to_string(),
            );
            return;
        }
        if line == "/clear" || line == "/new" {
            self.entries.clear();
            self.history.clear();
            todo::clear(&self.todo_store);
            self.session_id = session::new_session_id();
            self.in_assistant = false;
            self.in_reasoning = false;
            self.scroll = 0;
            self.auto_scroll = true;
            self.system("Conversation cleared.".to_string());
            return;
        }
        if line == "/exit" || line == "/quit" {
            self.quit = true;
            return;
        }
        if let Some(rest) = line.strip_prefix("/mode") {
            let rest = rest.trim();
            if rest.is_empty() {
                self.system(format!("mode: {}", self.mode.as_str()));
                return;
            }
            match rest.parse::<Mode>() {
                Ok(mode @ (Mode::Plan | Mode::Auto)) => {
                    self.mode = mode;
                    self.system(format!("mode set to {}", mode.as_str()));
                }
                Ok(_) => {
                    self.system("TUI supports only plan and auto modes; use `chat` for ask/auto-edit approvals.".to_string());
                }
                Err(e) => self.error(e),
            }
            return;
        }
        if let Some(rest) = line.strip_prefix("/model") {
            let rest = rest.trim();
            if rest.is_empty() {
                self.system(format!(
                    "profile: {} (model {})",
                    self.profile_label, self.model_label
                ));
                return;
            }
            match ModelState::new(&self.cfg, Some(rest)) {
                Ok(state) => {
                    let active = state.active_profile();
                    self.profile = Some(rest.to_string());
                    self.profile_label = active.name.clone();
                    self.model_label = active.model.clone();
                    self.system(format!(
                        "profile set to {} (model {})",
                        self.profile_label, self.model_label
                    ));
                }
                Err(e) => self.error(format!(
                    "model profile error: {}",
                    redact::scrub_str(&e.to_string())
                )),
            }
            return;
        }
        self.system(format!("unknown command '{line}'; try /help"));
    }

    fn handle_key(&mut self, key: KeyEvent) -> KeyAction {
        if key.kind != KeyEventKind::Press {
            return KeyAction::Done;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if (ctrl && matches!(key.code, KeyCode::Char('c'))) || key.code == KeyCode::Esc {
            self.quit = true;
            return KeyAction::Quit;
        }
        match key.code {
            KeyCode::PageUp => {
                self.auto_scroll = false;
                self.scroll = self.scroll.saturating_sub(self.page_height.max(1));
                return KeyAction::Done;
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(self.page_height.max(1));
                return KeyAction::Done;
            }
            KeyCode::End if !self.running => {
                self.auto_scroll = true;
                return KeyAction::Done;
            }
            _ => {}
        }
        if self.running {
            return KeyAction::Done;
        }
        if ctrl && matches!(key.code, KeyCode::Char('u')) {
            self.input.clear();
            return KeyAction::Done;
        }
        match key.code {
            KeyCode::Char(c) if !ctrl => {
                if self.input.chars().count() < MAX_INPUT_CHARS {
                    self.input.push(c);
                }
            }
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Enter => {
                let raw = std::mem::take(&mut self.input);
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() {
                    return KeyAction::Done;
                }
                if trimmed.starts_with('/') {
                    self.handle_slash(&trimmed);
                    if self.quit {
                        return KeyAction::Quit;
                    }
                    return KeyAction::Done;
                }
                self.in_assistant = false;
                self.in_reasoning = false;
                self.push_entry(Role::User, trimmed.clone());
                self.auto_scroll = true;
                return KeyAction::Start(trimmed);
            }
            _ => {}
        }
        KeyAction::Done
    }

    fn handle_msg(&mut self, msg: TuiMsg) -> bool {
        match msg {
            TuiMsg::Delta(text) => {
                self.append_delta(&text);
                self.auto_scroll = true;
            }
            TuiMsg::Reasoning(text) => {
                self.append_reasoning(&text);
                self.auto_scroll = true;
            }
            TuiMsg::ToolStarted(call) => {
                self.in_assistant = false;
                self.in_reasoning = false;
                self.push_entry(Role::Tool, format!("call {call}"));
                self.status = "running tool...".into();
                self.auto_scroll = true;
            }
            TuiMsg::ToolFinished(text) => {
                self.push_entry(Role::Tool, text);
                self.status = "thinking...".into();
                self.auto_scroll = true;
            }
            TuiMsg::Warning(warning) => {
                self.system(format!("warning: {warning}"));
                self.auto_scroll = true;
            }
            TuiMsg::ProfileChanged { profile, model } => {
                self.profile_label = profile;
                self.model_label = model;
            }
            TuiMsg::Completed {
                messages,
                tool_calls,
                tokens_in,
                tokens_out,
                turns,
            } => {
                self.history.extend(messages);
                self.in_assistant = false;
                self.in_reasoning = false;
                self.running = false;
                self.status = format!(
                    "done: {turns} turns, {tool_calls} tools, {tokens_in} in / {tokens_out} out tokens"
                );
                self.auto_scroll = true;
                return true;
            }
            TuiMsg::Failed(err) => {
                self.error(format!("run failed: {err}"));
                self.in_assistant = false;
                self.in_reasoning = false;
                self.running = false;
                self.status = "error".into();
                self.auto_scroll = true;
                return true;
            }
        }
        false
    }

    fn start_run(&mut self, prompt: String) -> (mpsc::UnboundedReceiver<TuiMsg>, JoinHandle<()>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let cfg = self.cfg.clone();
        let workspace = self.workspace.clone();
        let workspace_key = self.workspace_key.clone();
        let mode = self.mode;
        let profile = self.profile.clone();
        let history = self.history.clone();
        let todo_store = self.todo_store.clone();
        let session_id = self.session_id.clone();
        let task_tx = tx.clone();
        self.running = true;
        self.status = "thinking...".into();
        let handle = tokio::spawn(async move {
            let outcome: Result<(), String> = async {
                let model_state = Arc::new(
                    ModelState::new(&cfg, profile.as_deref())
                        .map_err(|e| redact::scrub_str(&e.to_string()))?,
                );
                let active = model_state.active_profile();
                let _ = tx.send(TuiMsg::ProfileChanged {
                    profile: active.name.clone(),
                    model: active.model.clone(),
                });
                let mut history = history;
                session::trim_history(&mut history, active.history_budget_chars);
                let policy = Arc::new(Policy::new(
                    mode,
                    false,
                    cfg.agent.auto_approve_commands.clone(),
                ));
                policy.set_web_allow(cfg.web.allow.clone(), cfg.web.allow_localhost);
                let checkpoints = CheckpointStore::new(Path::new(&workspace));
                let mcp_hub = McpHub::connect_all(&cfg.mcp_servers, &policy).await;
                let built = agent::build(
                    &cfg,
                    &workspace,
                    policy,
                    todo_store.clone(),
                    checkpoints.clone(),
                    model_state.clone(),
                    mcp_hub.tools(),
                );
                let outcome = match built {
                    Ok(agent) => {
                        let meta = run::RunMeta {
                            session: session_id.clone(),
                            prompt: prompt.clone(),
                            workspace: workspace_key.clone(),
                            mode: mode.as_str().to_string(),
                            model: active.model.clone(),
                            profile: active.name.clone(),
                            job: None,
                            parent: None,
                        };
                        let mut consumer = TuiConsumer {
                            tx: tx.clone(),
                            streamed: false,
                        };
                        let opts = run::RunOptions {
                            mode,
                            nudge_on_no_tools: cfg.agent.nudge_on_no_tools,
                            max_turns: None,
                            checkpoints: Some(checkpoints.clone()),
                            model_state: Some(model_state.clone()),
                        };
                        match run::execute(
                            &agent,
                            &prompt,
                            history.clone(),
                            &meta,
                            &mut consumer,
                            &opts,
                        )
                        .await
                        {
                            Ok(res) => {
                                let mut updated = history;
                                updated.extend(res.messages.iter().cloned());
                                session::trim_history(&mut updated, active.history_budget_chars);
                                let _ = session::save(
                                    &session_id,
                                    &workspace_key,
                                    &active.model,
                                    &updated,
                                    &todo::snapshot(&todo_store),
                                    &checkpoints.entries(),
                                );
                                let _ = tx.send(TuiMsg::Completed {
                                    messages: res.messages,
                                    tool_calls: res.tool_calls,
                                    tokens_in: res.tokens_in,
                                    tokens_out: res.tokens_out,
                                    turns: res.turns,
                                });
                                Ok(())
                            }
                            Err(e) => Err(redact::scrub_str(&e.to_string())),
                        }
                    }
                    Err(e) => Err(redact::scrub_str(&e.to_string())),
                };
                mcp_hub.close_all().await;
                outcome
            }
            .await;
            if let Err(err) = outcome {
                let _ = task_tx.send(TuiMsg::Failed(err));
            }
        });
        (rx, handle)
    }

    fn wrapped_lines(&self, width: usize) -> Vec<Line<'static>> {
        let width = width.max(12);
        let mut out = Vec::new();
        for entry in &self.entries {
            let (prefix, style) = match entry.role {
                Role::User => (
                    "you>   ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Role::Assistant => ("ai>    ", Style::default().fg(Color::White)),
                Role::Tool => ("tool>  ", Style::default().fg(Color::Yellow)),
                Role::System => ("sys>   ", Style::default().fg(Color::DarkGray)),
                Role::Error => ("err>   ", Style::default().fg(Color::Red)),
                Role::Reasoning => (
                    "think> ",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                ),
            };
            let indent = " ".repeat(prefix.chars().count());
            let wrap_width = width.saturating_sub(prefix.chars().count()).max(4);
            let mut first = true;
            let meaningful = if entry.text.is_empty() {
                " "
            } else {
                entry.text.as_str()
            };
            for raw_line in meaningful.split('\n') {
                let clean = raw_line.replace('\t', "    ");
                let chars: Vec<char> = clean.chars().collect();
                if chars.is_empty() {
                    let marker = if first { prefix } else { indent.as_str() };
                    out.push(Line::from(Span::styled(marker.to_string(), style)));
                    first = false;
                    continue;
                }
                let mut start = 0;
                while start < chars.len() {
                    let end = (start + wrap_width).min(chars.len());
                    let chunk: String = chars[start..end].iter().collect();
                    let marker = if first { prefix } else { indent.as_str() };
                    out.push(Line::from(Span::styled(format!("{marker}{chunk}"), style)));
                    first = false;
                    start = end;
                }
            }
        }
        out
    }

    fn render(&mut self, frame: &mut Frame) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Min(3),
                Constraint::Length(3),
                Constraint::Length(1),
            ])
            .split(frame.area());

        let header = Paragraph::new(vec![
            Line::from(vec![
                Span::styled(" profile ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    self.profile_label.clone(),
                    Style::default().fg(Color::Yellow),
                ),
                Span::styled("  model ", Style::default().fg(Color::DarkGray)),
                Span::styled(self.model_label.clone(), Style::default().fg(Color::Cyan)),
                Span::styled("  mode ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    self.mode.as_str().to_string(),
                    Style::default().fg(Color::Green),
                ),
            ]),
            Line::from(vec![
                Span::styled(" workspace ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    clip(&self.workspace, 160),
                    Style::default().fg(Color::White),
                ),
            ]),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" norbs-parrot tui "),
        );
        frame.render_widget(header, chunks[0]);

        let inner_width = chunks[1].width.saturating_sub(2) as usize;
        let inner_height = chunks[1].height.saturating_sub(2);
        self.page_height = inner_height.max(1);
        let lines = self.wrapped_lines(inner_width);
        let total = lines.len();
        let max_scroll = total.saturating_sub(inner_height as usize) as u16;
        let scroll = if self.auto_scroll {
            max_scroll
        } else {
            self.scroll.min(max_scroll)
        };
        self.scroll = scroll;
        let transcript = Paragraph::new(Text::from(lines)).scroll((scroll, 0)).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" conversation "),
        );
        frame.render_widget(transcript, chunks[1]);

        let input_border = if self.running {
            Style::default().fg(Color::DarkGray)
        } else if self.mode == Mode::Auto {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::Cyan)
        };
        let input_text = if self.input.is_empty() {
            Line::from(Span::styled(
                "Type a request or /help",
                Style::default().fg(Color::DarkGray),
            ))
        } else {
            Line::from(Span::styled(
                self.input.clone(),
                Style::default().fg(Color::White),
            ))
        };
        let input = Paragraph::new(input_text).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(input_border)
                .title(format!(" message · {} ", self.status)),
        );
        frame.render_widget(input, chunks[2]);

        let footer = if self.running {
            Line::from(Span::styled(
                " running...  Esc/Ctrl-C quit  PgUp/PgDn scroll",
                Style::default().fg(Color::Yellow),
            ))
        } else {
            Line::from(Span::styled(
                " Enter send  /help commands  PgUp/PgDn scroll  Esc/Ctrl-C quit",
                Style::default().fg(Color::DarkGray),
            ))
        };
        frame.render_widget(Paragraph::new(footer), chunks[3]);
    }
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut TuiApp,
) -> Result<()> {
    let mut events = EventStream::new();
    let mut run_rx: Option<mpsc::UnboundedReceiver<TuiMsg>> = None;
    loop {
        terminal.draw(|frame| app.render(frame))?;
        let rx_future = async {
            match run_rx.as_mut() {
                Some(rx) => rx.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            event = events.next() => {
                match event {
                    Some(Ok(Event::Key(key))) => {
                        match app.handle_key(key) {
                            KeyAction::Done => {}
                            KeyAction::Quit => {
                                if let Some(handle) = app.run_handle_take() {
                                    handle.abort();
                                }
                                break;
                            }
                            KeyAction::Start(prompt) => {
                                let (rx, handle) = app.start_run(prompt);
                                run_rx = Some(rx);
                                app.run_handle_set(handle);
                            }
                        }
                    }
                    Some(Ok(Event::Resize(..))) => {}
                    Some(Err(e)) => return Err(e.into()),
                    None => break,
                    _ => {}
                }
            }
            msg = rx_future => {
                match msg {
                    Some(msg) => {
                        let finished = app.handle_msg(msg);
                        if finished {
                            run_rx = None;
                            app.run_handle_take();
                        }
                    }
                    None => {
                        run_rx = None;
                        app.running = false;
                        app.run_handle_take();
                    }
                }
            }
        }
    }
    Ok(())
}

pub async fn run(cfg: Config, workspace: &str, mode: Mode, profile: Option<&str>) -> Result<()> {
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        anyhow::bail!("tui needs an interactive terminal; use `chat` or `run` in scripts/pipes");
    }
    let mut app = TuiApp::new(cfg, workspace, mode, profile)?;
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(e) = execute!(stdout, EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(e.into());
    }
    let mut terminal = match Terminal::new(CrosstermBackend::new(stdout)) {
        Ok(t) => t,
        Err(e) => {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
            return Err(e.into());
        }
    };
    let result = run_loop(&mut terminal, &mut app).await;
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_mode_only_allows_plan_and_auto() {
        assert_eq!(tui_start_mode(Mode::Plan), (Mode::Plan, false));
        assert_eq!(tui_start_mode(Mode::Auto), (Mode::Auto, false));
        assert_eq!(tui_start_mode(Mode::Ask), (Mode::Plan, true));
        assert_eq!(tui_start_mode(Mode::AutoEdit), (Mode::Plan, true));
    }

    #[test]
    fn clipping_and_tool_preview_are_bounded() {
        assert_eq!(clip("hello", 10), "hello");
        assert_eq!(clip(" hello world ", 8), " hell...");
        let mut args = Map::new();
        args.insert("path".into(), Value::String("x".repeat(300)));
        let call = format_tool_call("read_file", &args);
        assert!(call.starts_with("read_file {"));
        assert!(call.chars().count() <= MAX_TOOL_PREVIEW_CHARS + 12);
    }
}
