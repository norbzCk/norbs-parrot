//! Terminal rendering: streams the agent's work live so you can watch it
//! think, call tools, and read their results.

use crate::run::{RunConsumer, RunEvent};
use serde_json::{Map, Value};
use std::{
    io::{IsTerminal, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
    time::Instant,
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

fn print_todo(text: &str) {
    const MAX_LINES: usize = 12;
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        println!("  {} {}", green("✓"), dim("(no todo list)"));
        return;
    }
    println!("  {} {}", green("✓"), truncate(lines[0], 110));
    for line in lines.iter().skip(1).take(MAX_LINES) {
        println!("    {}", truncate(line, 110));
    }
    if lines.len() > MAX_LINES + 1 {
        println!("    {}", dim(&format!("… {} more items", lines.len() - MAX_LINES - 1)));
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

/// Terminal renderer: a consumer of the core run event stream.
pub struct UiConsumer {
    profile: String,
    started: Instant,
    tool_calls: usize,
    tokens_in: u64,
    tokens_out: u64,
    streamed_text: bool,
    in_text: bool,
    in_reasoning: bool,
    waiting: bool,
    wait_label: &'static str,
    wait_shown: bool,
    frame: usize,
    draft_name: Option<String>,
    draft_json: String,
    draft_open: bool,
}

impl UiConsumer {
    pub fn new(profile: impl Into<String>) -> Self {
        Self {
            profile: profile.into(),
            started: Instant::now(),
            tool_calls: 0,
            tokens_in: 0,
            tokens_out: 0,
            streamed_text: false,
            in_text: false,
            in_reasoning: false,
            waiting: true,
            wait_label: "thinking",
            wait_shown: false,
            frame: 0,
            draft_name: None,
            draft_json: String::new(),
            draft_open: false,
        }
    }

    fn close_draft(&mut self) {
        if self.draft_open {
            clear_line();
            self.draft_open = false;
            self.draft_name = None;
            self.draft_json.clear();
        }
    }

    fn close_text(&mut self) {
        if self.in_text || self.in_reasoning {
            println!();
            self.in_text = false;
            self.in_reasoning = false;
        }
    }
}

impl Default for UiConsumer {
    fn default() -> Self {
        Self::new("local")
    }
}

impl RunConsumer for UiConsumer {
    fn on_tick(&mut self, _frame: usize, elapsed: f32) {
        if self.waiting && !self.draft_open && !self.in_text && !self.in_reasoning {
            self.frame = self.frame.wrapping_add(1);
            self.wait_shown = draw_wait(self.frame, self.wait_label, elapsed) || self.wait_shown;
        }
    }

    fn on_event(&mut self, event: &RunEvent) {
        match event {
            RunEvent::ToolStreamStarted { name } => {
                self.close_text();
                if tty() {
                    self.draft_json.clear();
                    if self.draft_open {
                        clear_line();
                    }
                    self.draft_name = Some(name.clone());
                    print!("\n  {} {}", color256("214", "⚡"), color256("226", name));
                    flush();
                    self.draft_open = true;
                }
                self.waiting = false;
            }
            RunEvent::ToolStreamArgs { name, args } => {
                if self.draft_open {
                    let summary = summarize_call(name, args);
                    clear_line();
                    print!(
                        "  {} {}  {}",
                        color256("214", "⚡"),
                        color256("226", name),
                        summary
                    );
                    flush();
                }
                self.waiting = false;
            }
            RunEvent::TextDelta(text) => {
                if self.draft_open {
                    clear_line();
                    self.draft_open = false;
                    self.draft_name = None;
                    self.draft_json.clear();
                }
                if self.in_reasoning {
                    println!();
                    self.in_reasoning = false;
                }
                if !self.in_text {
                    print!("{} ", color256("51", "●"));
                    self.in_text = true;
                }
                self.streamed_text = true;
                print!("{text}");
                flush();
                self.waiting = false;
            }
            RunEvent::ReasoningDelta(text) => {
                if self.draft_open {
                    clear_line();
                    self.draft_open = false;
                    self.draft_name = None;
                    self.draft_json.clear();
                }
                if self.in_text {
                    println!();
                    self.in_text = false;
                }
                if !self.in_reasoning {
                    print!("  {} ", paint("38;5;141", "💭"));
                    self.in_reasoning = true;
                }
                print!("{}", dim(text));
                flush();
                self.waiting = false;
            }
            RunEvent::TextEnded | RunEvent::ReasoningEnded => {
                self.close_text();
                self.waiting = true;
                self.wait_label = "thinking";
            }
            RunEvent::ToolStarted { name, args } => {
                self.close_text();
                self.tool_calls += 1;
                let summary = crate::redact::scrub_str(&summarize_call(name, args));
                if self.draft_open {
                    clear_line();
                    self.draft_open = false;
                    self.draft_name = None;
                    self.draft_json.clear();
                    println!(
                        "  {} {}  {}",
                        color256("51", "▶"),
                        color256("226", name),
                        summary
                    );
                } else {
                    println!(
                        "\n  {} {}  {}",
                        color256("51", "▶"),
                        color256("226", name),
                        summary
                    );
                }
                if name == "write_file" {
                    print_write_preview(args);
                }
                flush();
                self.waiting = true;
                self.wait_label = "running";
            }
            RunEvent::ToolFinished { name, ok, text } => {
                self.close_draft();
                let clean = crate::redact::scrub_str(text);
                if name == "todo_write" && *ok {
                    print_todo(&clean);
                } else {
                    print_result(&clean, !*ok);
                }
                self.waiting = true;
                self.wait_label = "thinking";
            }
            RunEvent::Usage { input, output } => {
                self.tokens_in += input;
                self.tokens_out += output;
            }
            RunEvent::Retry => {
                println!("  {}", dim("retrying that model turn"));
                self.waiting = true;
                self.wait_label = "retrying";
            }
            RunEvent::Warning(msg) => {
                println!("\n  {} {}", yellow("warning:"), crate::redact::scrub_str(msg));
            }
            RunEvent::ProfileChanged { profile, model } => {
                self.profile = profile.clone();
                println!(
                    "\n  {} {}  {}",
                    color256("51", "↳ profile"),
                    color256("226", profile),
                    dim(model)
                );
            }
            RunEvent::Final { output, messages } => {
                let _ = messages;
                if self.draft_open {
                    clear_line();
                    self.draft_open = false;
                }
                self.close_text();
                if !self.streamed_text {
                    println!("\n  {} {}", color256("51", "●"), output);
                }
                let secs = self.started.elapsed().as_secs_f32();
                let mut footer = format!(
                    "{secs:.1}s · {} tool calls · profile {}",
                    self.tool_calls, self.profile
                );
                if self.tokens_in + self.tokens_out > 0 {
                    footer.push_str(&format!(
                        " · {} in / {} out tokens",
                        self.tokens_in, self.tokens_out
                    ));
                }
                println!("\n  {} {}", color256("51", "── done:"), footer);
                self.waiting = false;
            }
            RunEvent::Stopped { reason } => match reason.as_str() {
                "loop" => {
                    if self.draft_open {
                        clear_line();
                        self.draft_open = false;
                    }
                    println!(
                        "\n{}",
                        color256(
                            "214",
                            &format!("  ■ stopped: the same tool call was repeated {} times (stuck loop). Try a smaller or clearer task.", 3)
                        )
                    );
                    self.waiting = false;
                }
                "interrupted" => {
                    if self.wait_shown || self.draft_open {
                        clear_line();
                    }
                    self.close_text();
                    println!("{}", paint("1;38;5;214", "\n  ■ stopped by you (Ctrl-C)"));
                    self.waiting = false;
                }
                other => {
                    println!("\n  {} {}", yellow("stopped:"), other);
                    self.waiting = false;
                }
            },
        }
    }
}
