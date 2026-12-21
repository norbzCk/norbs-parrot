//! Terminal rendering: streams the agent's work live so you can watch it
//! think, call tools, and read their results.

use anyhow::{anyhow, Result};
use crate::runlog;
use futures::StreamExt;
use rig::{
    agent::{AgentRunner, MultiTurnStreamItem, PromptResponse},
    message::{AssistantContent, ToolResultContent},
    streaming::{Item, PartKind, StreamEvent},
};
use serde_json::{json, Map, Value};
use std::{
    io::{IsTerminal, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
    time::{Duration, Instant},
};

// ---------- colors ----------

fn tty() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::io::stdout().is_terminal())
}

pub fn is_tty() -> bool {
    tty()
}

/// True while an approval prompt owns the terminal; the spinner must not draw.
static PROMPTING: AtomicBool = AtomicBool::new(false);

pub fn set_prompting(on: bool) {
    PROMPTING.store(on, Ordering::SeqCst);
}

fn color_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| tty() && std::env::var_os("NO_COLOR").is_none())
}

pub fn paint(code: &str, s: &str) -> String {
    if color_on() {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}
pub fn dim(s: &str) -> String { paint("2", s) }
pub fn green(s: &str) -> String { paint("1;32", s) }
pub fn red(s: &str) -> String { paint("1;31", s) }
pub fn yellow(s: &str) -> String { paint("1;33", s) }

pub fn color256(code: &str, s: &str) -> String {
    paint(&format!("1;38;5;{code}"), s)
}

fn flush() {
    let _ = std::io::stdout().flush();
}

// ---------- banner ----------

const PARROT: [&str; 16] = [
    "                  :--:",
    "              :-=**=-=+-",
    "            :==**:-== :*=",
    "            **-*=  :%= =*",
    "            -=*+%===-: -*",
    "               +=-=====*+",
    "              ++:*-::::-#:",
    "              #:#-      -%:",
    "              #-*-       =*",
    "              =*-*:       #-",
    "               =++#=:     =*",
    "                :-+%+=-:   #:",
    "               :  -# -@+===*-   ::",
    "      :===========++==+=::#=:- -==:",
    "                          :*=%- ",
    "                           :*=:",
];

const PARROT_COLORS: [&str; 16] = [
    "226", "220", "214", "208", "202", "196", "196", "202", "208", "214", "220", "226",
    "190", "154", "118", "82",
];

const WORDMARK: [&str; 5] = [
    r"               _                                  _   ",
    r"  _ _  ___ _ _| |__ ______ _ __  __ _ _ _ _ _ ___| |_ ",
    r" | ' \/ _ \ '_| '_ (_-<___| '_ \/ _` | '_| '_/ _ \  _|",
    r" |_||_\___/_| |_.__/__/   | .__/\__,_|_| |_| \___/\__|",
    r"                          |_|                         ",
];

const WORDMARK_COLORS: [&str; 5] = ["51", "45", "39", "201", "207"];

pub fn banner() {
    println!();
    for (i, line) in PARROT.iter().enumerate() {
        println!("  {}", color256(PARROT_COLORS[i], line));
    }
    println!();
    for (i, line) in WORDMARK.iter().enumerate() {
        println!("  {}", color256(WORDMARK_COLORS[i], line));
    }
    println!();
    println!(
        "  {}  {}  {}",
        color256("51", "norbs-parrot"),
        dim("·"),
        dim("local coding agent")
    );
    println!();
}

// ---------- spinner ----------

const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn draw_wait(frame: usize, label: &str, secs: f32) -> bool {
    if !tty() || PROMPTING.load(Ordering::SeqCst) {
        return false;
    }
    print!(
        "\r\x1b[K  {} {} {}",
        color256("51", SPIN[frame % SPIN.len()]),
        color256("250", label),
        dim(&format!("· {secs:.0}s"))
    );
    flush();
    true
}

fn clear_line() {
    if tty() {
        print!("\r\x1b[K");
        flush();
    }
}

// ---------- formatting helpers ----------

fn truncate(s: &str, max: usize) -> String {
    let one_line: String = s.replace('\n', " ");
    if one_line.chars().count() <= max {
        one_line
    } else {
        let cut: String = one_line.chars().take(max).collect();
        format!("{cut}…")
    }
}

fn str_arg<'a>(args: &'a Map<String, Value>, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or("")
}

/// A short, human-readable description of a tool call.
fn summarize_call(name: &str, args: &Map<String, Value>) -> String {
    match name {
        "write_file" => format!(
            "{}  ({} bytes)",
            str_arg(args, "path"),
            str_arg(args, "content").len()
        ),
        "edit_file" => format!(
            "{}  ({} -> {} lines)",
            str_arg(args, "path"),
            str_arg(args, "old_text").lines().count(),
            str_arg(args, "new_text").lines().count()
        ),
        "grep" => {
            let mut s = truncate(str_arg(args, "pattern"), 60);
            let g = str_arg(args, "glob");
            let p = str_arg(args, "path");
            if !g.is_empty() {
                s.push_str(&format!("  in {g}"));
            } else if !p.is_empty() {
                s.push_str(&format!("  in {p}"));
            }
            s
        }
        "glob" => str_arg(args, "pattern").to_string(),
        "read_file" | "list_dir" => {
            let p = str_arg(args, "path");
            if p.is_empty() { ".".into() } else { p.into() }
        }
        "run_command" => {
            let argv: Vec<String> = args
                .get("args")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            truncate(&format!("{} {}", str_arg(args, "program"), argv.join(" ")), 100)
        }
        "git" => {
            let mut s = str_arg(args, "action").to_string();
            for key in ["branch", "message"] {
                let v = str_arg(args, key);
                if !v.is_empty() {
                    s.push_str(&format!("  {}", truncate(v, 70)));
                }
            }
            s
        }
        _ => truncate(&Value::Object(args.clone()).to_string(), 100),
    }
}

fn result_text(content: &[ToolResultContent]) -> String {
    content
        .iter()
        .map(|c| match c {
            ToolResultContent::Text(t) => t.text.clone(),
            ToolResultContent::Json { value } => value.to_string(),
            _ => "[non-text result]".to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Show the first lines of a tool result, indented and colored.
fn print_result(text: &str, is_error: bool) {
    const MAX_LINES: usize = 8;
    let failed = is_error || text.trim_start().starts_with("ERROR");
    let mark = if failed { red("✗") } else { green("✓") };

    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        println!("  {mark} {}", dim("(no output)"));
        return;
    }
    for (i, line) in lines.iter().take(MAX_LINES).enumerate() {
        let shown = truncate(line, 110);
        let shown = if failed { red(&shown) } else { shown };
        if i == 0 {
            println!("  {mark} {shown}");
        } else {
            println!("    {shown}");
        }
    }
    if lines.len() > MAX_LINES {
        println!("    {}", dim(&format!("… {} more lines", lines.len() - MAX_LINES)));
    }
}

fn print_write_preview(args: &Map<String, Value>) {
    const MAX_LINES: usize = 12;
    let content = str_arg(args, "content");
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        println!("    {} {}", dim("│"), dim("(empty file)"));
        return;
    }
    for line in lines.iter().take(MAX_LINES) {
        println!("    {} {}", dim("│"), truncate(line, 100));
    }
    if lines.len() > MAX_LINES {
        println!(
            "    {} {}",
            dim("│"),
            dim(&format!("… {} more lines", lines.len() - MAX_LINES))
        );
    }
}

// ---------- the live run ----------

/// What a run is about; written to the run log.
pub struct RunMeta {
    pub session: String,
    pub prompt: String,
    pub workspace: String,
    pub mode: String,
    pub model: String,
}

#[derive(Default)]
struct Stats {
    tool_calls: usize,
    tokens_in: u64,
    tokens_out: u64,
}

/// The same tool call this many times in a row is treated as a stuck loop.
const LOOP_LIMIT: usize = 3;

/// Drive a run to completion, rendering each event as it happens.
/// Ctrl-C stops the task (the process keeps running in chat mode).
/// Every run is recorded in the JSONL run log.
pub async fn drive(runner: AgentRunner, meta: &RunMeta) -> Result<PromptResponse> {
    runlog::event(
        "run_start",
        &meta.session,
        json!({
            "prompt": runlog::clip(&meta.prompt, 4000),
            "workspace": meta.workspace,
            "mode": meta.mode,
            "model": meta.model,
        }),
    );
    let started = Instant::now();
    let mut stats = Stats::default();
    let result = drive_inner(runner, meta, &mut stats).await;

    let (status, error) = match &result {
        Ok(_) => ("ok", None),
        Err(e) if e.to_string() == "interrupted" => ("interrupted", None),
        Err(e) if e.to_string() == "loop detected" => ("loop", None),
        Err(e) => ("error", Some(e.to_string())),
    };
    runlog::event(
        "run_end",
        &meta.session,
        json!({
            "status": status,
            "error": error,
            "secs": started.elapsed().as_secs_f32(),
            "tool_calls": stats.tool_calls,
            "tokens_in": stats.tokens_in,
            "tokens_out": stats.tokens_out,
            "answer": result.as_ref().ok().map(|r| runlog::clip(&r.output(), 4000)),
        }),
    );
    result
}

async fn drive_inner(runner: AgentRunner, meta: &RunMeta, stats: &mut Stats) -> Result<PromptResponse> {
    let started = Instant::now();
    let mut recent_calls: Vec<String> = Vec::new();
    let mut stream = Box::pin(runner.stream());
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut ticker = tokio::time::interval(Duration::from_millis(90));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut streamed_text = false;
    let mut in_text = false;
    let mut in_reasoning = false;
    let mut waiting = true;
    let mut wait_label = "thinking";
    let mut wait_shown = false;
    let mut frame = 0usize;
    let mut draft_name: Option<String> = None;
    let mut draft_json = String::new();
    let mut draft_open = false;

    loop {
        tokio::select! {
            item = stream.next() => {
                waiting = false;
                if wait_shown {
                    clear_line();
                    wait_shown = false;
                }
                let Some(item) = item else {
                    if draft_open {
                        clear_line();
                    }
                    return Err(anyhow!("the run ended without a final response"));
                };
                let item = item.map_err(|e| anyhow!("{e}"))?;

                match item {
                    MultiTurnStreamItem::StreamAssistantItem(Item::Event(ev)) => match ev {
                        StreamEvent::Start { kind: PartKind::ToolCall, name: Some(name), .. } => {
                            if in_text || in_reasoning {
                                println!();
                                in_text = false;
                                in_reasoning = false;
                            }
                            if tty() {
                                let name = name.as_str().to_string();
                                draft_json.clear();
                                if draft_open {
                                    clear_line();
                                }
                                draft_name = Some(name.clone());
                                print!("\n  {} {}", color256("214", "⚡"), color256("226", &name));
                                flush();
                                draft_open = true;
                            }
                        }
                        StreamEvent::Arguments { json, .. } => {
                            if draft_open {
                                draft_json.push_str(&json);
                                let name = draft_name.clone().unwrap_or_default();
                                let partial = rig::streaming::parse_partial_arguments(&draft_json);
                                let summary = summarize_call(&name, &partial);
                                clear_line();
                                print!(
                                    "  {} {}  {}",
                                    color256("214", "⚡"),
                                    color256("226", &name),
                                    summary
                                );
                                flush();
                            }
                        }
                        StreamEvent::End {
                            content: AssistantContent::Text(_) | AssistantContent::Reasoning(_),
                            ..
                        } => {
                            if in_text || in_reasoning {
                                println!();
                                in_text = false;
                                in_reasoning = false;
                            }
                            waiting = true;
                            wait_label = "thinking";
                        }
                        StreamEvent::Text { text, .. } => {
                            if draft_open {
                                clear_line();
                                draft_open = false;
                                draft_name = None;
                                draft_json.clear();
                            }
                            if in_reasoning {
                                println!();
                                in_reasoning = false;
                            }
                            if !in_text {
                                print!("{} ", color256("51", "●"));
                                in_text = true;
                            }
                            streamed_text = true;
                            print!("{text}");
                            flush();
                        }
                        StreamEvent::Reasoning { text, .. } => {
                            if draft_open {
                                clear_line();
                                draft_open = false;
                                draft_name = None;
                                draft_json.clear();
                            }
                            if in_text {
                                println!();
                                in_text = false;
                            }
                            if !in_reasoning {
                                print!("  {} ", paint("38;5;141", "💭"));
                                in_reasoning = true;
                            }
                            print!("{}", dim(&text));
                            flush();
                        }
                        _ => {}
                    },
                    MultiTurnStreamItem::ToolExecutionStarted { tool_call } => {
                        if in_text || in_reasoning {
                            println!();
                            in_text = false;
                            in_reasoning = false;
                        }
                        stats.tool_calls += 1;
                        let name = tool_call.function.name.clone();
                        let args_value =
                            Value::Object(tool_call.function.arguments.clone());
                        runlog::event(
                            "tool_call",
                            &meta.session,
                            json!({
                                "name": &name,
                                "args": runlog::clip(&args_value.to_string(), 1500),
                            }),
                        );
                        let signature = format!("{name}:{args_value}");
                        recent_calls.push(signature);
                        if recent_calls.len() > LOOP_LIMIT {
                            recent_calls.remove(0);
                        }
                        if recent_calls.len() == LOOP_LIMIT
                            && recent_calls.iter().all(|c| c == &recent_calls[0])
                        {
                            if draft_open {
                                clear_line();
                            }
                            println!(
                                "\n{}",
                                color256(
                                    "214",
                                    &format!("  ■ stopped: the same tool call was repeated {LOOP_LIMIT} times (stuck loop). Try a smaller or clearer task.")
                                )
                            );
                            return Err(anyhow!("loop detected"));
                        }
                        let summary =
                            summarize_call(&name, &tool_call.function.arguments);
                        if draft_open {
                            clear_line();
                            draft_open = false;
                            draft_name = None;
                            draft_json.clear();
                            println!(
                                "  {} {}  {}",
                                color256("51", "▶"),
                                color256("226", &name),
                                summary
                            );
                        } else {
                            println!(
                                "\n  {} {}  {}",
                                color256("51", "▶"),
                                color256("226", &name),
                                summary
                            );
                        }
                        if name == "write_file" {
                            print_write_preview(&tool_call.function.arguments);
                        }
                        flush();
                        waiting = true;
                        wait_label = "running";
                    }
                    MultiTurnStreamItem::ToolResult { tool_result } => {
                        if draft_open {
                            clear_line();
                            draft_open = false;
                            draft_name = None;
                            draft_json.clear();
                        }
                        let text = result_text(&tool_result.content);
                        runlog::event(
                            "tool_result",
                            &meta.session,
                            json!({
                                "name": tool_result.name.to_string(),
                                "ok": !(tool_result.is_error || text.trim_start().starts_with("ERROR")),
                                "text": runlog::clip(&text, 2000),
                            }),
                        );
                        print_result(&text, tool_result.is_error);
                        waiting = true;
                        wait_label = "thinking";
                    }
                    MultiTurnStreamItem::CompletionCall(call) => {
                        stats.tokens_in += call.usage.input_tokens.unwrap_or(0);
                        stats.tokens_out += call.usage.output_tokens.unwrap_or(0);
                    }
                    MultiTurnStreamItem::ModelTurnRetried { .. } => {
                        println!("  {}", dim("retrying that model turn"));
                        waiting = true;
                        wait_label = "retrying";
                    }
                    MultiTurnStreamItem::FinalResponse(resp) => {
                        if draft_open {
                            clear_line();
                        }
                        if in_text || in_reasoning {
                            println!();
                        }
                        if !streamed_text {
                            println!("\n  {} {}", color256("51", "●"), resp.output());
                        }
                        let secs = started.elapsed().as_secs_f32();
                        let mut footer = format!("{secs:.1}s · {} tool calls", stats.tool_calls);
                        if stats.tokens_in + stats.tokens_out > 0 {
                            footer.push_str(&format!(
                                " · {} in / {} out tokens",
                                stats.tokens_in, stats.tokens_out
                            ));
                        }
                        println!("\n  {} {}", color256("51", "── done:"), footer);
                        return Ok(resp);
                    }
                    _ => {}
                }
            }
            _ = ticker.tick() => {
                if waiting && !draft_open && !in_text && !in_reasoning {
                    frame = frame.wrapping_add(1);
                    let secs = started.elapsed().as_secs_f32();
                    wait_shown = draw_wait(frame, wait_label, secs) || wait_shown;
                }
            }
            _ = &mut ctrl_c => {
                if wait_shown || draft_open {
                    clear_line();
                }
                if in_text || in_reasoning {
                    println!();
                }
                println!("{}", paint("1;38;5;214", "\n  ■ stopped by you (Ctrl-C)"));
                return Err(anyhow!("interrupted"));
            }
        }
    }
}
