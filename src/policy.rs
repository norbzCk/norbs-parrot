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
    collections::{HashMap, HashSet},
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
    /// Switch to another model profile (remote escalation).
    Escalate { profile: String },
    /// Call a tool on an MCP server. `args_preview` is shown before approval.
    Mcp { server: String, tool: String, args_preview: String },
    /// Fetch a URL over the network.
    Fetch { url: String, host: String },
    /// Persist a memory note for later sessions.
    Remember { note: String, scope: String },
}

/// Trust level configured for one MCP server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum McpTrust {
    #[default]
    Ask,
    ReadOnly,
    Trusted,
}

impl FromStr for McpTrust {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" | "" => Ok(McpTrust::Ask),
            "read_only" | "read-only" | "readonly" => Ok(McpTrust::ReadOnly),
            "trusted" => Ok(McpTrust::Trusted),
            other => Err(format!("unknown MCP trust '{other}'; choose ask, read_only or trusted")),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct McpRule {
    trust: McpTrust,
    read_only_tools: HashSet<String>,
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
    always_mcp: Mutex<HashSet<String>>,
    always_fetch_hosts: Mutex<HashSet<String>>,
    mcp_rules: Mutex<HashMap<String, McpRule>>,
    web_allow: RwLock<HashSet<String>>,
    web_allow_localhost: AtomicBool,
    allow_unattended_escalation: AtomicBool,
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
            always_mcp: Mutex::new(HashSet::new()),
            always_fetch_hosts: Mutex::new(HashSet::new()),
            mcp_rules: Mutex::new(HashMap::new()),
            web_allow: RwLock::new(HashSet::new()),
            web_allow_localhost: AtomicBool::new(false),
            allow_unattended_escalation: AtomicBool::new(false),
            #[cfg(test)]
            scripted: Mutex::new(Default::default()),
        }
    }

    fn reset_always(&self) {
        self.always_edit.store(false, Ordering::Relaxed);
        self.always_commit.store(false, Ordering::Relaxed);
        self.always_commands.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.always_mcp.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.always_fetch_hosts.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Configure an MCP server's trust level and which advertised tools are read-only.
    pub fn register_mcp_server(&self, server: &str, trust: McpTrust, read_only_tools: HashSet<String>) {
        self.mcp_rules.lock().unwrap_or_else(|e| e.into_inner()).insert(
            server.to_string(),
            McpRule { trust, read_only_tools },
        );
    }

    /// Configure domains that `web_fetch` may use without prompting.
    pub fn set_web_allow(&self, domains: Vec<String>, allow_localhost: bool) {
        let set: HashSet<String> = domains
            .into_iter()
            .map(|d| d.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
        *self.web_allow.write().unwrap_or_else(|e| e.into_inner()) = set;
        self.web_allow_localhost.store(allow_localhost, Ordering::Relaxed);
    }

    pub fn set_allow_unattended_escalation(&self, allow: bool) {
        self.allow_unattended_escalation.store(allow, Ordering::Relaxed);
    }

    fn mcp_rule(&self, server: &str) -> McpRule {
        self.mcp_rules
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(server)
            .cloned()
            .unwrap_or_default()
    }

    fn is_web_allowed(&self, host: &str) -> bool {
        let host = host.trim().to_ascii_lowercase().trim_end_matches('.').to_string();
        if self.web_allow_localhost.load(Ordering::Relaxed)
            && matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]")
        {
            return true;
        }
        let set = self.web_allow.read().unwrap_or_else(|e| e.into_inner());
        set.iter().any(|pattern| {
            pattern
                .strip_prefix("*.")
                .map(|suffix| host.ends_with(&format!(".{suffix}")))
                .unwrap_or_else(|| host == *pattern)
        })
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

        // Escalation to a remote profile always requires a human decision the
        // first time; unattended runs are off unless the job explicitly opts in.
        if let Action::Escalate { profile } = &action {
            if !self.interactive {
                if self.allow_unattended_escalation.load(Ordering::Relaxed) {
                    return Ok(());
                }
                return Err(
                    "escalation is disabled in unattended runs unless the job sets allow_escalation = true"
                        .into(),
                );
            }
            let header = format!("Escalate to remote profile '{profile}'?");
            let detail = "Prompts and conversation context will be sent to this profile's provider.".to_string();
            return match self.ask(header, detail, None).await {
                Choice::Yes | Choice::Always => Ok(()),
                Choice::No => Err(declined()),
            };
        }

        // web_fetch: allow-listed hosts are automatic; anything else asks even
        // in auto mode. Plan/unattended runs only reach allow-listed hosts.
        if let Action::Fetch { url, host } = &action {
            let allowed = self.is_web_allowed(host);
            if allowed {
                return Ok(());
            }
            if mode == Mode::Plan {
                return Err(format!(
                    "PLAN mode may only fetch allow-listed hosts; '{host}' is not in [web] allow"
                ));
            }
            let already = self
                .always_fetch_hosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&host.to_ascii_lowercase());
            if already {
                return Ok(());
            }
            if !self.interactive {
                return Err(format!(
                    "unattended run may only fetch allow-listed hosts; '{host}' is not in [web] allow"
                ));
            }
            let header = format!("Fetch URL: {url}");
            let detail = format!("host: {host}");
            return match self.ask(header, detail, Some("always allow this host")).await {
                Choice::Yes => Ok(()),
                Choice::Always => {
                    self.always_fetch_hosts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(host.to_ascii_lowercase());
                    Ok(())
                }
                Choice::No => Err(declined()),
            };
        }

        // MCP: plan and unattended runs are restricted to trusted read-only
        // tools; auto mode allows everything; ask/auto-edit prompt with an
        // option to remember the exact server+tool.
        if let Action::Mcp { server, tool, .. } = &action {
            let rule = self.mcp_rule(server);
            let read_only = rule.read_only_tools.contains(tool);
            if mode == Mode::Plan {
                if read_only && matches!(rule.trust, McpTrust::ReadOnly | McpTrust::Trusted) {
                    return Ok(());
                }
                return Err(format!(
                    "PLAN mode only allows read-only MCP tools on read_only/trusted servers; refused {server}.{tool}"
                ));
            }
            if !self.interactive {
                if read_only && rule.trust == McpTrust::Trusted {
                    return Ok(());
                }
                return Err(format!(
                    "unattended run only allows read-only tools on trusted MCP servers; refused {server}.{tool}"
                ));
            }
            if mode == Mode::Auto {
                return Ok(());
            }
            let key = format!("{server}\x1f{tool}");
            if self.always_mcp.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
                return Ok(());
            }
            return match self.confirm(action).await {
                Ok(()) => Ok(()),
                Err(e) => Err(e),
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
                Action::Remember { .. } => Err(plan_refusal("save memory notes")),
                Action::Push { .. } | Action::Escalate { .. } | Action::Fetch { .. } | Action::Mcp { .. } => {
                    unreachable!("handled above")
                }
            },
            Mode::Auto => Ok(()),
            Mode::AutoEdit => match &action {
                Action::Command { line, .. } if !self.is_trusted(line) => self.confirm(action).await,
                Action::Remember { .. } => Ok(()),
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
            Action::Mcp { server, tool, .. } => self
                .always_mcp
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&format!("{server}\x1f{tool}")),
            Action::Fetch { host, .. } => self
                .always_fetch_hosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&host.to_ascii_lowercase()),
            Action::Remember { .. } => false,
            Action::Branch | Action::Push { .. } | Action::Escalate { .. } => true,
        };
        if already {
            return Ok(());
        }
        if !self.interactive {
            return Err("this needs approval but the run is unattended; it was not done".into());
        }

        let (header, detail, always_label): (String, String, Option<&'static str>) = match &action {
            Action::Edit { title, detail } => {
                (title.clone(), detail.clone(), Some("always allow file changes"))
            }
            Action::Command { line, cwd } => (
                format!("Run command: {line}"),
                format!("cwd: {cwd}"),
                Some("always allow this exact command"),
            ),
            Action::Commit { message } => {
                (format!("Commit all changes: \"{message}\""), String::new(), Some("always allow commits"))
            }
            Action::Mcp { server, tool, args_preview } => (
                format!("Call MCP tool: {server}.{tool}"),
                format!("arguments: {args_preview}"),
                Some("always allow this MCP tool"),
            ),
            Action::Fetch { url, host } => (
                format!("Fetch URL: {url}"),
                format!("host: {host}"),
                Some("always allow this host"),
            ),
            Action::Remember { note, scope } => (
                format!("Save memory note ({scope}): {note}"),
                String::new(),
                None,
            ),
            Action::Escalate { profile } => (
                format!("Escalate to remote profile '{profile}'?"),
                String::new(),
                None,
            ),
            Action::Branch | Action::Push { .. } => return Ok(()),
        };
        match self.ask(header, detail, always_label).await {
            Choice::Yes => Ok(()),
            Choice::Always => {
                match action {
                    Action::Edit { .. } => self.always_edit.store(true, Ordering::Relaxed),
                    Action::Commit { .. } => self.always_commit.store(true, Ordering::Relaxed),
                    Action::Command { line, .. } => {
                        self.always_commands.lock().unwrap_or_else(|e| e.into_inner()).insert(line);
                    }
                    Action::Mcp { server, tool, .. } => {
                        self.always_mcp
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(format!("{server}\x1f{tool}"));
                    }
                    Action::Fetch { host, .. } => {
                        self.always_fetch_hosts
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(host.to_ascii_lowercase());
                    }
                    Action::Remember { .. } => {}
                    Action::Branch | Action::Push { .. } | Action::Escalate { .. } => {}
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
        static ASK_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _ask_guard = ASK_LOCK.lock().await;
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

    #[tokio::test]
    async fn web_allowlist_matches_exact_and_subdomains_only() {
        let p = policy(Mode::Plan, false);
        p.set_web_allow(vec!["example.com".into(), "*.wild.test".into()], false);
        let fetch = |host: &str| Action::Fetch {
            url: format!("https://{host}/"),
            host: host.into(),
        };
        assert!(p.authorize(fetch("example.com")).await.is_ok());
        assert!(p.authorize(fetch("sub.wild.test")).await.is_ok());
        assert!(p.authorize(fetch("wild.test")).await.is_err());
        assert!(p.authorize(fetch("api.example.com")).await.is_err());
        assert!(p.authorize(fetch("notexample.com")).await.is_err());
    }

    #[tokio::test]
    async fn escalation_approval_and_unattended_opt_in() {
        let esc = || Action::Escalate { profile: "remote".into() };
        let p = policy(Mode::Plan, true);
        script(&p, &[Choice::Yes]);
        assert!(p.authorize(esc()).await.is_ok(), "interactive plan escalation still asks");
        let unattended = policy(Mode::Plan, false);
        assert!(unattended.authorize(esc()).await.is_err());
        unattended.set_allow_unattended_escalation(true);
        assert!(unattended.authorize(esc()).await.is_ok());
    }

    #[test]
    fn set_mode_takes_effect() {
        let p = policy(Mode::Ask, true);
        p.set_mode(Mode::Plan);
        assert_eq!(p.mode(), Mode::Plan);
    }
}
