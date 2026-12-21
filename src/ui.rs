//! Terminal rendering: streams the agent's work live so you can watch it
//! think, call tools, and read their results.

use anyhow::{anyhow, Result};
use futures::StreamExt;
use rig::{
    agent::{AgentRunner, MultiTurnStreamItem, PromptResponse},
    message::ToolResultContent,
    streaming::{Item, StreamEvent},
};
use serde_json::{Map, Value};
use std::{
    io::{IsTerminal, Write},
    sync::OnceLock,
    time::{Duration, Instant},
};

// ---------- colors ----------

fn tty() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::io::stdout().is_terminal())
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

fn color256(code: &str, s: &str) -> String {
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
    if !tty() {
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

// ---------- the live run ----------

/// Drive a run to completion, rendering each event as it happens.
/// Ctrl-C stops the task (the process keeps running in chat mode).
pub async fn drive(runner: AgentRunner) -> Result<PromptResponse> {
    let started = Instant::now();
    let mut stream = Box::pin(runner.stream());
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut ticker = tokio::time::interval(Duration::from_millis(90));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut tool_calls = 0usize;
    let mut tokens_in = 0u64;
    let mut tokens_out = 0u64;
    let mut streamed_text = false;
    let mut in_text = false;
    let mut in_reasoning = false;
    let mut waiting = true;
    let mut wait_label = "thinking";
    let mut wait_shown = false;
    let mut frame = 0usize;

    loop {
        tokio::select! {
            item = stream.next() => {
                waiting = false;
                if wait_shown {
                    clear_line();
                    wait_shown = false;
                }
                let Some(item) = item else {
                    return Err(anyhow!("the run ended without a final response"));
                };
                let item = item.map_err(|e| anyhow!("{e}"))?;

                match item {
                    MultiTurnStreamItem::StreamAssistantItem(Item::Event(ev)) => match ev {
                        StreamEvent::Text { text, .. } => {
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
                        tool_calls += 1;
                        println!(
                            "\n  {} {}  {}",
                            color256("51", "▶"),
                            color256("226", &tool_call.function.name),
                            summarize_call(&tool_call.function.name, &tool_call.function.arguments)
                        );
                        flush();
                        waiting = true;
                        wait_label = "running";
                    }
                    MultiTurnStreamItem::ToolResult { tool_result } => {
                        let text = result_text(&tool_result.content);
                        print_result(&text, tool_result.is_error);
                        waiting = true;
                        wait_label = "thinking";
                    }
                    MultiTurnStreamItem::CompletionCall(call) => {
                        tokens_in += call.usage.input_tokens.unwrap_or(0);
                        tokens_out += call.usage.output_tokens.unwrap_or(0);
                    }
                    MultiTurnStreamItem::ModelTurnRetried { .. } => {
                        println!("  {}", dim("retrying that model turn"));
                        waiting = true;
                        wait_label = "retrying";
                    }
                    MultiTurnStreamItem::FinalResponse(resp) => {
                        if in_text || in_reasoning {
                            println!();
                        }
                        if !streamed_text {
                            println!("\n  {} {}", color256("51", "●"), resp.output());
                        }
                        let secs = started.elapsed().as_secs_f32();
                        let mut footer = format!("{secs:.1}s · {tool_calls} tool calls");
                        if tokens_in + tokens_out > 0 {
                            footer.push_str(&format!(" · {tokens_in} in / {tokens_out} out tokens"));
                        }
                        println!("\n  {} {}", color256("51", "── done:"), footer);
                        return Ok(resp);
                    }
                    _ => {}
                }
            }
            _ = ticker.tick() => {
                if waiting {
                    frame = frame.wrapping_add(1);
                    let secs = started.elapsed().as_secs_f32();
                    wait_shown = draw_wait(frame, wait_label, secs) || wait_shown;
                }
            }
            _ = &mut ctrl_c => {
                if wait_shown {
                    clear_line();
                }
                if in_text {
                    println!();
                }
                println!("{}", paint("1;38;5;214", "\n  ■ stopped by you (Ctrl-C)"));
                return Err(anyhow!("interrupted"));
            }
        }
    }
}
