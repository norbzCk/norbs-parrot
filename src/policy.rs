//! Permission policy: decides whether the agent may edit files, run commands,
//! commit or push, and asks the human when the current mode requires it.
//!
//! Modes (safest first):
//!   plan       read-only. Edits, commits, pushes and untrusted commands are refused.
//!   ask        every edit, commit and untrusted command needs your approval.
//!   auto-edit  edits and commits are automatic; untrusted commands still ask.
//!   auto       no prompts (the sandbox, allowlist and branch rules still apply).
//!
//! A command is "trusted" when it matches a prefix in `auto_approve_commands`
//! (for example "cargo test"). Pushing always needs a human, in every mode,
//! and is refused entirely in unattended runs.

use crate::ui;
use std::{
    collections::HashSet,
    str::FromStr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, RwLock,
    },
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Plan,
    Ask,
    AutoEdit,
    Auto,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Plan, Mode::Ask, Mode::AutoEdit, Mode::Auto];

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Plan => "plan",
            Mode::Ask => "ask",
            Mode::AutoEdit => "auto-edit",
            Mode::Auto => "auto",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Mode::Plan => "read-only: investigate and plan, change nothing",
            Mode::Ask => "approve every edit, commit and command",
            Mode::AutoEdit => "edits and commits are automatic, commands ask",
            Mode::Auto => "no prompts (sandbox and branch rules still apply)",
        }
    }
}

impl FromStr for Mode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "plan" => Ok(Mode::Plan),
            "ask" => Ok(Mode::Ask),
            "auto-edit" | "autoedit" => Ok(Mode::AutoEdit),
            "auto" => Ok(Mode::Auto),
            other => Err(format!(
                "unknown mode '{other}'; choose one of: plan, ask, auto-edit, auto"
            )),
        }
    }
}

/// Something the agent wants to do that may need approval.
pub enum Action {
    /// Create or change a file. `detail` is a preview (diff or head of the file).
    Edit { title: String, detail: String },
    /// Run an allowlisted program. `line` is "program arg arg ..." and `cwd`
    /// is the exact directory it will run in.
    Command { line: String, cwd: String },
    /// Stage everything and commit.
    Commit { message: String },
    /// Create and switch to a new branch.
    Branch,
    /// Push the current branch to origin.
    Push { branch: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Yes,
    No,
    Always,
}

pub struct Policy {
    mode: RwLock<Mode>,
    /// A human is at the terminal and can answer prompts.
    interactive: bool,
    trusted: Vec<String>,
    /// "Always" answers are scoped narrowly: file changes, commits, and exact
    /// command lines are separate, so allowing one never allows the others.
    always_edit: AtomicBool,
    always_commit: AtomicBool,
    always_commands: Mutex<HashSet<String>>,
    /// Test hook: answers handed out instead of prompting a terminal.
    #[cfg(test)]
    scripted: Mutex<std::collections::VecDeque<Choice>>,
}

impl Policy {
    pub fn new(mode: Mode, interactive: bool, trusted: Vec<String>) -> Self {
        Self {
            mode: RwLock::new(mode),
            interactive,
            trusted,
            always_edit: AtomicBool::new(false),
            always_commit: AtomicBool::new(false),
            always_commands: Mutex::new(HashSet::new()),
            #[cfg(test)]
            scripted: Mutex::new(Default::default()),
        }
    }

    fn reset_always(&self) {
        self.always_edit.store(false, Ordering::Relaxed);
        self.always_commit.store(false, Ordering::Relaxed);
        self.always_commands.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn mode(&self) -> Mode {
        *self.mode.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_mode(&self, mode: Mode) {
        *self.mode.write().unwrap_or_else(|e| e.into_inner()) = mode;
        // Switching modes resets any "always allow" the user granted earlier.
        self.reset_always();
    }

    /// True when `line` starts with one of the trusted command prefixes.
    pub fn is_trusted(&self, line: &str) -> bool {
        let line = line.trim();
        self.trusted.iter().any(|p| {
            let p = p.trim();
            !p.is_empty() && (line == p || line.starts_with(&format!("{p} ")))
        })
    }

    /// `Ok(())` means go ahead. `Err(msg)` is shown to the model so it can
    /// adapt (do not retry, explain the plan instead, and so on).
    pub async fn authorize(&self, action: Action) -> Result<(), String> {
        let mode = self.mode();

        // Pushing: always a human decision.
        if let Action::Push { branch } = &action {
            if mode == Mode::Plan {
                return Err(plan_refusal("push"));
            }
            if !self.interactive {
                return Err("pushing is disabled in unattended runs; a human must push".into());
            }
            let header = format!("Push branch '{branch}' to origin?");
            return match self.ask(header, String::new(), None).await {
                Choice::Yes | Choice::Always => Ok(()),
                Choice::No => Err(declined()),
            };
        }

        match mode {
            Mode::Plan => match &action {
                Action::Command { line, .. } if self.is_trusted(line) => Ok(()),
                Action::Command { .. } => Err(
                    "PLAN mode only allows trusted read/test commands. \
                     Describe the command in your plan instead."
                        .into(),
                ),
                Action::Edit { .. } => Err(plan_refusal("edit files")),
                Action::Commit { .. } => Err(plan_refusal("commit")),
                Action::Branch => Err(plan_refusal("create branches")),
                Action::Push { .. } => unreachable!("handled above"),
            },
            Mode::Auto => Ok(()),
            Mode::AutoEdit => match &action {
                Action::Command { line, .. } if !self.is_trusted(line) => self.confirm(action).await,
                _ => Ok(()),
            },
            Mode::Ask => match &action {
                Action::Branch => Ok(()),
                Action::Command { line, .. } if self.is_trusted(line) => Ok(()),
                _ => self.confirm(action).await,
            },
        }
    }

    /// Ask the human about `action` (edits, commits, untrusted commands).
    async fn confirm(&self, action: Action) -> Result<(), String> {
        // Which "always allow" (if any) already covers this action?
        let already = match &action {
            Action::Edit { .. } => self.always_edit.load(Ordering::Relaxed),
            Action::Commit { .. } => self.always_commit.load(Ordering::Relaxed),
            Action::Command { line, .. } => self
                .always_commands
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(line),
            Action::Branch | Action::Push { .. } => true,
        };
        if already {
            return Ok(());
        }
        if !self.interactive {
            return Err("this needs approval but the run is unattended; it was not done".into());
        }

        let (header, detail, always_label) = match &action {
            Action::Edit { title, detail } => (title.clone(), detail.clone(), "always allow file changes"),
            Action::Command { line, cwd } => (
                format!("Run command: {line}"),
                format!("cwd: {cwd}"),
                "always allow this exact command",
            ),
            Action::Commit { message } => {
                (format!("Commit all changes: \"{message}\""), String::new(), "always allow commits")
            }
            Action::Branch | Action::Push { .. } => return Ok(()),
        };
        match self.ask(header, detail, Some(always_label)).await {
            Choice::Yes => Ok(()),
            Choice::Always => {
                match action {
                    Action::Edit { .. } => self.always_edit.store(true, Ordering::Relaxed),
                    Action::Commit { .. } => self.always_commit.store(true, Ordering::Relaxed),
                    Action::Command { line, .. } => {
                        self.always_commands.lock().unwrap_or_else(|e| e.into_inner()).insert(line);
                    }
                    Action::Branch | Action::Push { .. } => {}
                }
                Ok(())
            }
            Choice::No => Err(declined()),
        }
    }

    /// Show the question and read one answer. Uses a raw-mode line editor so
    /// Ctrl-C at the prompt means "no" and never leaves a stray read behind.
    /// When there is a preview, `d` reprints it in full and asks again.
    async fn ask(&self, header: String, detail: String, always_label: Option<&'static str>) -> Choice {
        #[cfg(test)]
        if let Some(c) = self.scripted.lock().unwrap_or_else(|e| e.into_inner()).pop_front() {
            return c;
        }
        let allow_always = always_label.is_some();
        let has_detail = !detail.trim().is_empty();
        tokio::task::spawn_blocking(move || {
            ui::set_prompting(true);
            if ui::is_tty() {
                // Let the spinner task notice the flag before we draw.
                std::thread::sleep(Duration::from_millis(150));
                print!("\r\x1b[K");
            }
            println!("  {} {}", ui::yellow("?"), ui::paint("1", &header));
            let preview: Vec<&str> = detail.lines().collect();
            const INITIAL_PREVIEW: usize = 16;
            for line in preview.iter().take(INITIAL_PREVIEW) {
                println!("    {line}");
            }
            if preview.len() > INITIAL_PREVIEW {
                println!(
                    "    {}",
                    ui::dim(&format!(
                        "… {} more lines · press d to see the full preview",
                        preview.len() - INITIAL_PREVIEW
                    ))
                );
            }

            let options = match (always_label, has_detail) {
                (Some(label), true) => format!("[y]es / [n]o / [d]iff / [a] {label}"),
                (Some(label), false) => format!("[y]es / [n]o / [a] {label}"),
                (None, true) => "[y]es / [n]o / [d]iff".to_string(),
                (None, false) => "[y]es / [n]o".to_string(),
            };
            let raw = format!("  approve? {options}: ");
            let styled = format!("  {} {options}: ", ui::yellow("approve?"));

            let choice = loop {
                let answer = rustyline::DefaultEditor::new()
                    .and_then(|mut rl| rl.readline(&(raw.as_str(), styled.as_str())));
                let Ok(s) = answer else { break Choice::No };
                let answer = s.trim().to_ascii_lowercase();
                match answer.as_str() {
                    "y" | "yes" => break Choice::Yes,
                    "a" | "always" if allow_always => break Choice::Always,
                    "d" | "diff" if has_detail => {
                        const FULL_PREVIEW: usize = 200;
                        println!("  {} {}", ui::yellow("?"), ui::paint("1", &header));
                        for line in preview.iter().take(FULL_PREVIEW) {
                            println!("    {line}");
                        }
                        if preview.len() > FULL_PREVIEW {
                            println!(
                                "    {}",
                                ui::dim(&format!(
                                    "… {} more lines not shown",
                                    preview.len() - FULL_PREVIEW
                                ))
                            );
                        }
                    }
                    _ => break Choice::No,
                }
            };
            ui::set_prompting(false);
            choice
        })
        .await
        .unwrap_or(Choice::No)
    }
}

fn plan_refusal(what: &str) -> String {
    format!("PLAN mode is read-only: cannot {what}. Put it in your plan instead.")
}

fn declined() -> String {
    "the user declined this action. Do not retry it; continue without it or ask what they want instead.".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(mode: Mode, interactive: bool) -> Policy {
        Policy::new(mode, interactive, vec!["cargo test".into(), "ls".into()])
    }

    fn edit() -> Action {
        Action::Edit { title: "edit x".into(), detail: String::new() }
    }

    fn cmd(line: &str) -> Action {
        Action::Command { line: line.into(), cwd: "/tmp/work".into() }
    }

    #[test]
    fn parses_modes() {
        assert_eq!("plan".parse::<Mode>(), Ok(Mode::Plan));
        assert_eq!("Auto-Edit".parse::<Mode>(), Ok(Mode::AutoEdit));
        assert_eq!("auto_edit".parse::<Mode>(), Ok(Mode::AutoEdit));
        assert!("yolo".parse::<Mode>().is_err());
    }

    #[test]
    fn trusted_matches_whole_words_only() {
        let p = policy(Mode::Ask, true);
        assert!(p.is_trusted("cargo test"));
        assert!(p.is_trusted("cargo test --release"));
        assert!(p.is_trusted("ls -la"));
        assert!(!p.is_trusted("cargo testing"));
        assert!(!p.is_trusted("lsof"));
        assert!(!p.is_trusted("rm -rf x"));
    }

    #[tokio::test]
    async fn plan_mode_is_read_only_but_runs_trusted_commands() {
        let p = policy(Mode::Plan, false);
        assert!(p.authorize(edit()).await.is_err());
        assert!(p.authorize(Action::Commit { message: "m".into() }).await.is_err());
        assert!(p.authorize(Action::Branch).await.is_err());
        assert!(p.authorize(cmd("cargo test")).await.is_ok());
        assert!(p.authorize(cmd("rm x")).await.is_err());
    }

    #[tokio::test]
    async fn auto_mode_allows_everything_but_unattended_push() {
        let p = policy(Mode::Auto, false);
        assert!(p.authorize(edit()).await.is_ok());
        assert!(p.authorize(cmd("rm x")).await.is_ok());
        assert!(p.authorize(Action::Push { branch: "b".into() }).await.is_err());
    }

    #[tokio::test]
    async fn ask_mode_unattended_refuses_instead_of_hanging() {
        let p = policy(Mode::Ask, false);
        assert!(p.authorize(edit()).await.is_err());
        assert!(p.authorize(cmd("ls")).await.is_ok());
    }

    #[tokio::test]
    async fn auto_edit_allows_edits_and_commits() {
        let p = policy(Mode::AutoEdit, false);
        assert!(p.authorize(edit()).await.is_ok());
        assert!(p.authorize(Action::Commit { message: "m".into() }).await.is_ok());
        assert!(p.authorize(cmd("rm x")).await.is_err());
    }

    fn script(p: &Policy, answers: &[Choice]) {
        p.scripted.lock().unwrap().extend(answers.iter().copied());
    }

    fn commit() -> Action {
        Action::Commit { message: "m".into() }
    }

    #[tokio::test]
    async fn always_for_edits_does_not_approve_commits_or_commands() {
        let p = policy(Mode::Ask, true);
        script(&p, &[Choice::Always, Choice::No, Choice::No]);
        assert!(p.authorize(edit()).await.is_ok(), "user chose always for edits");
        assert!(p.authorize(edit()).await.is_ok(), "later edits no longer ask");
        // Commits and untrusted commands must still ask (and here the user says no).
        assert!(p.authorize(commit()).await.is_err());
        assert!(p.authorize(cmd("rm x")).await.is_err());
    }

    #[tokio::test]
    async fn always_for_a_command_covers_only_that_exact_line() {
        let p = policy(Mode::Ask, true);
        script(&p, &[Choice::Always, Choice::No]);
        let run = |l: &str| cmd(l);
        assert!(p.authorize(run("make build")).await.is_ok());
        assert!(p.authorize(run("make build")).await.is_ok(), "same line is remembered");
        assert!(p.authorize(run("make deploy")).await.is_err(), "a different line asks again");
    }

    #[tokio::test]
    async fn declining_blocks_and_push_never_offers_always() {
        let p = policy(Mode::Ask, true);
        script(&p, &[Choice::No, Choice::Always]);
        assert!(p.authorize(edit()).await.is_err());
        // For a push the scripted "Always" is treated as a plain yes, and not remembered.
        assert!(p.authorize(Action::Push { branch: "b".into() }).await.is_ok());
        script(&p, &[Choice::No]);
        assert!(p.authorize(Action::Push { branch: "b".into() }).await.is_err());
    }

    #[tokio::test]
    async fn changing_mode_forgets_always_answers() {
        let p = policy(Mode::Ask, true);
        script(&p, &[Choice::Always, Choice::No]);
        assert!(p.authorize(edit()).await.is_ok());
        p.set_mode(Mode::AutoEdit);
        p.set_mode(Mode::Ask);
        assert!(p.authorize(edit()).await.is_err(), "approval was reset by the mode change");
    }

    #[test]
    fn set_mode_takes_effect() {
        let p = policy(Mode::Ask, true);
        p.set_mode(Mode::Plan);
        assert_eq!(p.mode(), Mode::Plan);
    }
}
