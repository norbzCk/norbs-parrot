use crate::{
    checkpoint::CheckpointStore,
    config::{Config, LlmConfig},
    policy::{Action, Mode, Policy},
    profile::{self, ModelState, ResolvedProfile},
    runlog,
    tools::{
        delegate::{Delegate, ParallelDelegate},
        files::{EditFile, ListDir, ReadFile, WriteFile},
        memory::{Remember, SaveSkill, UseSkill},
        git::Git,
        sandbox::Sandbox,
        search::{GlobFiles, Grep},
        shell::RunCommand,
        todo::{TodoStore, TodoWrite},
        web::WebFetch,
    },
};
use anyhow::Result;
use rig::{
    tool::DynamicTool,
    agent::{
        Agent, AgentBuilder, AgentHook, HookContext, InvalidToolCallAction, InvalidToolCallContext,
        InvalidToolCallReason, ModelSelection, ModelSelectionAction,
    },
    providers::openai::{OpenAI, OpenAIConfig},
};
use std::{path::Path, sync::Arc};

const SYSTEM_PROMPT: &str = "\
You are norbs-parrot, a careful developer assistant working inside one git repository.

Rules:
- Look before you change: use grep, glob, list_dir and read_file to understand the code first.
- Change existing files with edit_file (small exact replacements). Use write_file only for new files.
- After changing code, run the project's tests with run_command and fix failures.
- Do your work on a feature branch (git action `branch`), never on main or master.
- Commit with a clear message (git action `commit`). Only push when the user asked you to.
- If a tool returns an ERROR, read it, adjust, and try again; do not repeat the same call.
- If the user declines an action, do not retry it.
- When you are done, reply with a short summary: what you did, what you ran, what is left.
- Never invent file contents or command output. If you are unsure, check with a tool.";

const PLAN_NOTE: &str = "\
You are in PLAN mode: you cannot modify anything. Investigate with the read and search tools, \
then reply with a clear, numbered plan (files to change, what to change, how to test). \
Do not try to edit, commit or push.";

const INSTRUCTION_FILES: [&str; 2] = ["AGENTS.md", ".norbs-parrot/AGENTS.md"];
const MAX_INSTRUCTION_BYTES: usize = 8_000;

/// Turn malformed tool arguments into an `ERROR:` tool result the model can recover from.
#[derive(Clone)]
struct MalformedArgsHook;

fn malformed_feedback(tool: &str, error: &str) -> String {
    format!(
        "ERROR: invalid JSON arguments for tool `{tool}`: {error}. Send a valid JSON object."
    )
}

impl AgentHook for MalformedArgsHook {
    async fn on_invalid_tool_call(
        &self,
        _ctx: &HookContext,
        event: &InvalidToolCallContext,
    ) -> Option<InvalidToolCallAction> {
        match &event.reason {
            InvalidToolCallReason::MalformedArguments { error } => {
                Some(InvalidToolCallAction::skip(malformed_feedback(&event.tool_name, error)))
            }
            _ => None,
        }
    }
}

/// The OpenAI-compatible client pointed at LM Studio (or any compatible server).
pub fn client(llm: &LlmConfig) -> OpenAI {
    OpenAIConfig::new(llm.api_key.clone())
        .with_base_url(llm.base_url.clone())
        .client()
}

/// The OpenAI-compatible client for one resolved profile.
pub fn client_for_profile(profile: &ResolvedProfile) -> OpenAI {
    OpenAIConfig::new(profile.api_key.clone())
        .with_base_url(profile.base_url.clone())
        .client()
}

/// Selects the active profile (and handles approved remote escalation) before
/// every model call. Selection is synchronous from Rig's point of view, but the
/// trait method is async so the first remote escalation can ask the human.
#[derive(Clone)]
struct ModelSwitchHook {
    state: Arc<ModelState>,
    policy: Arc<Policy>,
}

fn escalation_trigger(signals: &profile::ModelSignals, state: &ModelState) -> Option<&'static str> {
    let esc = state.escalation();
    if signals.loop_guard && esc.has_trigger("loop_guard") {
        Some("loop_guard")
    } else if signals.consecutive_tool_errors >= 3 && esc.has_trigger("tool_errors") {
        Some("tool_errors")
    } else if signals.turn >= signals.max_turns && signals.max_turns > 0 && esc.has_trigger("max_turns") {
        Some("max_turns")
    } else if signals.manual && esc.has_trigger("manual") {
        Some("manual")
    } else {
        None
    }
}

impl AgentHook for ModelSwitchHook {
    fn on_model_select(
        &self,
        _ctx: &HookContext,
        event: ModelSelection<'_>,
    ) -> ModelSelectionAction {
        let mut signals = self.state.signals();
        signals.turn = self.state.next_turn();
        signals.max_turns = self.state.active_profile().max_turns;
        if let Some(target) = profile::choose_model(&self.state, &signals) {
            let remote = self.state.profile(&target).map(|p| p.remote).unwrap_or(false);
            let mut approved = true;
            if remote && !self.state.escalation_approved() {
                match futures::executor::block_on(
                    self.policy.authorize(Action::Escalate { profile: target.clone() }),
                ) {
                    Ok(()) => self.state.mark_escalation_approved(),
                    Err(reason) => {
                        approved = false;
                        self.state.mark_escalation_declined();
                        let session = self.state.session().unwrap_or_default();
                        runlog::event(
                            "escalation_declined",
                            &session,
                            serde_json::json!({ "profile": target, "reason": reason }),
                        );
                    }
                }
            }
            if approved {
                let from = self.state.active_name();
                let model = self.state.profile(&target).map(|p| p.model).unwrap_or_default();
                if self.state.set_active(&target).is_ok() {
                    let session = self.state.session().unwrap_or_default();
                    let trigger = escalation_trigger(&signals, &self.state).unwrap_or("manual");
                    runlog::event(
                        "escalation",
                        &session,
                        serde_json::json!({
                            "from": from,
                            "profile": target,
                            "model": model,
                            "trigger": trigger,
                        }),
                    );
                }
            }
        }
        let active = self.state.active_name();
        if event.selected_model.as_str() == active {
            ModelSelectionAction::Continue
        } else {
            ModelSelectionAction::select(active)
        }
    }
}

/// Project-specific instructions the repo owner wrote for agents
/// (build/test commands, conventions, no-go areas). Read from the workspace root.
pub fn project_instructions(root: &Path) -> Option<(String, String)> {
    for name in INSTRUCTION_FILES {
        let Ok(text) = std::fs::read_to_string(root.join(name)) else { continue };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        return Some((name.to_string(), crate::tools::head(text, MAX_INSTRUCTION_BYTES)));
    }
    None
}

/// Build the system prompt for a workspace and mode.
pub fn preamble(cfg: &Config, root: &Path, mode: Mode) -> String {
    let mut p = SYSTEM_PROMPT.to_string();
    p.push_str(&format!("\n\nWorkspace root: {}", root.display()));
    if mode == Mode::Plan {
        p.push_str("\n\n");
        p.push_str(PLAN_NOTE);
    }
    if let Some((name, text)) = project_instructions(root) {
        p.push_str(&format!("\n\n## Project instructions (from {name})\n{text}"));
    }
    if let Some(section) = crate::skills::prompt_section(root) {
        p.push_str("\n\n");
        p.push_str(&section);
    }
    if let Some(section) = crate::memory::prompt_section(root) {
        p.push_str("\n\n");
        p.push_str(&section);
    }
    if !cfg.agent.extra_instructions.trim().is_empty() {
        p.push_str("\n\n");
        p.push_str(cfg.agent.extra_instructions.trim());
    }
    p
}

/// Build an agent confined to `workspace`. `policy` decides what needs approval
/// and is shared with every tool, so changing its mode takes effect immediately.
pub fn build(
    cfg: &Config,
    workspace: &str,
    policy: Arc<Policy>,
    todos: TodoStore,
    checkpoints: CheckpointStore,
    model_state: Arc<ModelState>,
    extra_tools: Vec<DynamicTool>,
) -> Result<Agent> {
    let sandbox = Sandbox::new(workspace)?;
    let sandbox_root = sandbox.root().to_path_buf();
    let preamble = preamble(cfg, sandbox.root(), policy.mode());
    let profiles = model_state.profiles().to_vec();
    let active = model_state.active_profile();

    // Chat Completions endpoint (`/v1/chat/completions`), which LM Studio serves.
    let mut builder = AgentBuilder::named_model(
        active.name.clone(),
        client_for_profile(&active).chat(active.model.clone()),
    )
    .add_hook(MalformedArgsHook)
    .add_hook(ModelSwitchHook {
        state: model_state.clone(),
        policy: policy.clone(),
    })
    .preamble(preamble)
    .temperature(active.temperature)
    .max_tokens(cfg.llm.max_response_tokens)
    .default_max_turns(active.max_turns)
    .dynamic_tools(extra_tools);
    for p in &profiles {
        if p.name != active.name {
            builder = builder.model_route(
                p.name.clone(),
                client_for_profile(p).chat(p.model.clone()),
            );
        }
    }

    // Always register the full toolset; the policy decides what is allowed in
    // the current mode, so the model never loses an ability just by switching modes.
    Ok(builder
        .tool(ReadFile(sandbox.clone()))
        .tool(ListDir(sandbox.clone()))
        .tool(Grep(sandbox.clone()))
        .tool(GlobFiles(sandbox.clone()))
        .tool(EditFile {
            sandbox: sandbox.clone(),
            policy: policy.clone(),
            checkpoints: checkpoints.clone(),
        })
        .tool(WriteFile {
            sandbox: sandbox.clone(),
            policy: policy.clone(),
            checkpoints: checkpoints.clone(),
        })
        .tool(RunCommand {
            sandbox: sandbox.clone(),
            allowed: cfg.agent.allowed_commands.clone(),
            policy: policy.clone(),
        })
        .tool(Git { sandbox, policy: policy.clone() })
        .tool(TodoWrite { store: todos })
        .tool(WebFetch {
            policy: policy.clone(),
            allow_localhost: cfg.web.allow_localhost,
            max_redirects: cfg.web.max_redirects,
            timeout_secs: cfg.web.timeout_secs,
        })
        .tool(Remember {
            policy: policy.clone(),
            workspace: sandbox_root.clone(),
        })
        .tool(SaveSkill {
            policy: policy.clone(),
            workspace: sandbox_root.clone(),
        })
        .tool(UseSkill { workspace: sandbox_root.clone() })
        .tool(Delegate {
            cfg: cfg.clone(),
            workspace: sandbox_root.clone(),
            model_state: model_state.clone(),
            policy: policy.clone(),
            checkpoints: checkpoints.clone(),
        })
        .tool(ParallelDelegate {
            cfg: cfg.clone(),
            workspace: sandbox_root,
            model_state: model_state.clone(),
            policy,
            checkpoints,
        })
        .build())
}

const SUBAGENT_PROMPT: &str = "\
You are a read-only subagent inside one git repository. Inspect files with read_file, \
list_dir, grep and glob (and git diff/log for review). Never edit files, run commands, \
commit or push; you have no such tools. Return a concise summary: findings, file:line \
references, and any uncertainty.";

const TEST_SUBAGENT_PROMPT: &str = "\
You are a test-writing subagent inside one git repository. Use read_file, list_dir, grep and glob \
to understand the code, write or edit focused tests with write_file/edit_file, and run allowlisted \
test commands when useful. Do not commit or push, do not delegate, and avoid changing production \
code unless a tiny testability fix is strictly necessary. Return a concise summary: files changed, \
tests written, command output, and any uncertainty.";

/// Build a subagent. Explore/review are read-only; `tests` may write test files
/// and run allowlisted commands under the shared parent policy and checkpoints.
/// No subagent gets `delegate`, so recursion is impossible. Uses
/// `[agents] subagent_profile`, else the active one.
pub fn build_subagent(
    cfg: &Config,
    workspace: &Path,
    role: &str,
    model_state: &ModelState,
    policy: Arc<Policy>,
    checkpoints: CheckpointStore,
) -> Result<Agent> {
    let sandbox = Sandbox::new(&workspace.to_string_lossy())?;
    let chosen = cfg
        .agents
        .subagent_profile
        .as_deref()
        .and_then(|name| model_state.profile(name))
        .unwrap_or_else(|| model_state.active_profile());
    let is_tests = role.eq_ignore_ascii_case("tests");
    let mut preamble = if is_tests { TEST_SUBAGENT_PROMPT } else { SUBAGENT_PROMPT }.to_string();
    preamble.push_str(&format!("\n\nWorkspace root: {}", sandbox.root().display()));
    preamble.push_str(&format!("\nRole: {role}"));
    let read_policy = Arc::new(Policy::new(
        Mode::Plan,
        false,
        cfg.agent.auto_approve_commands.clone(),
    ));
    read_policy.set_web_allow(cfg.web.allow.clone(), cfg.web.allow_localhost);
    let worker_policy = if is_tests { policy } else { read_policy.clone() };
    let mut builder = AgentBuilder::named_model(
        chosen.name.clone(),
        client_for_profile(&chosen).chat(chosen.model.clone()),
    )
    .add_hook(MalformedArgsHook)
    .preamble(preamble)
    .temperature(chosen.temperature)
    .max_tokens(cfg.llm.max_response_tokens)
    .default_max_turns(6)
    .tool(ReadFile(sandbox.clone()))
    .tool(ListDir(sandbox.clone()))
    .tool(Grep(sandbox.clone()))
    .tool(GlobFiles(sandbox.clone()));
    if is_tests {
        builder = builder
            .tool(EditFile {
                sandbox: sandbox.clone(),
                policy: worker_policy.clone(),
                checkpoints: checkpoints.clone(),
            })
            .tool(WriteFile {
                sandbox: sandbox.clone(),
                policy: worker_policy.clone(),
                checkpoints,
            })
            .tool(RunCommand {
                sandbox: sandbox.clone(),
                allowed: cfg.agent.allowed_commands.clone(),
                policy: worker_policy,
            });
    } else if role.eq_ignore_ascii_case("review") {
        builder = builder.tool(Git { sandbox, policy: read_policy });
    }
    Ok(builder.build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("np-agent-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join(".norbs-parrot")).unwrap();
        d
    }

    #[test]
    fn loads_agents_md_from_root() {
        let d = dir("root");
        fs::write(d.join("AGENTS.md"), "Run tests with `make test`.\n").unwrap();
        let (name, text) = project_instructions(&d).unwrap();
        assert_eq!(name, "AGENTS.md");
        assert!(text.contains("make test"));
    }

    #[test]
    fn falls_back_to_hidden_dir_and_ignores_empty() {
        let d = dir("hidden");
        fs::write(d.join("AGENTS.md"), "   \n").unwrap();
        fs::write(d.join(".norbs-parrot/AGENTS.md"), "Never touch vendor/.").unwrap();
        let (name, text) = project_instructions(&d).unwrap();
        assert_eq!(name, ".norbs-parrot/AGENTS.md");
        assert!(text.contains("vendor"));
    }

    #[test]
    fn long_instructions_are_capped() {
        let d = dir("long");
        fs::write(d.join("AGENTS.md"), "x".repeat(50_000)).unwrap();
        let (_, text) = project_instructions(&d).unwrap();
        assert!(text.len() < MAX_INSTRUCTION_BYTES + 100);
    }

    #[test]
    fn no_file_means_no_instructions() {
        assert!(project_instructions(&dir("none")).is_none());
    }

    #[test]
    fn malformed_feedback_is_an_error_line() {
        let msg = malformed_feedback("read_file", "expected value at line 1");
        assert!(msg.starts_with("ERROR:"));
        assert!(msg.contains("read_file"));
        assert!(msg.contains("expected value"));
    }

    fn test_config(workspace: &Path) -> Config {
        toml::from_str(&format!(
            r#"
            [llm]
            base_url = "http://127.0.0.1:1/v1"
            api_key = "k"
            model = "m"
            max_response_tokens = 123
            [agent]
            workspace = "{}"
            allowed_commands = ["ls"]
            "#,
            workspace.display()
        ))
        .unwrap()
    }

    fn tool_names(mode: Mode) -> Vec<String> {
        let d = dir(&format!("tools-{}", mode.as_str()));
        let cfg = test_config(&d);
        let policy = Arc::new(Policy::new(mode, false, vec![]));
        let state = Arc::new(ModelState::new(&cfg, None).unwrap());
        let agent = build(
            &cfg,
            d.to_str().unwrap(),
            policy,
            crate::tools::todo::new_store(vec![]),
            CheckpointStore::new(&d),
            state,
            Vec::new(),
        )
        .unwrap();
        let mut names: Vec<String> = agent
            .tool_server_handle()
            .snapshot()
            .names()
            .map(str::to_string)
            .collect();
        names.sort();
        names
    }

    #[test]
    fn subagents_are_read_only_and_never_get_delegate() {
        let d = dir("subagents");
        let cfg = test_config(&d);
        let state = ModelState::new(&cfg, None).unwrap();
        let policy = Arc::new(Policy::new(Mode::Plan, false, vec![]));
        let ckpt = CheckpointStore::new(&d);
        let explore = build_subagent(&cfg, &d, "explore", &state, policy.clone(), ckpt.clone()).unwrap();
        let review = build_subagent(&cfg, &d, "review", &state, policy.clone(), ckpt.clone()).unwrap();
        let tests = build_subagent(&cfg, &d, "tests", &state, policy, ckpt).unwrap();
        let names = |agent: &Agent| -> Vec<String> {
            let mut n: Vec<String> = agent
                .tool_server_handle()
                .snapshot()
                .names()
                .map(str::to_string)
                .collect();
            n.sort();
            n
        };
        let explore_names = names(&explore);
        assert_eq!(explore_names, ["glob", "grep", "list_dir", "read_file"]);
        let review_names = names(&review);
        assert_eq!(review_names, ["git", "glob", "grep", "list_dir", "read_file"]);
        let tests_names = names(&tests);
        assert_eq!(tests_names, ["edit_file", "glob", "grep", "list_dir", "read_file", "run_command", "write_file"]);
        for tool in ["edit_file", "write_file", "run_command", "web_fetch", "remember", "delegate", "delegate_parallel"] {
            assert!(!explore_names.contains(&tool.to_string()));
            assert!(!review_names.contains(&tool.to_string()));
        }
        assert!(!explore_names.contains(&"git".to_string()));
        assert!(review_names.contains(&"git".to_string()));
        assert!(!tests_names.contains(&"delegate".to_string()));
        assert!(!tests_names.contains(&"delegate_parallel".to_string()));
    }

    #[test]
    fn every_mode_exposes_the_full_toolset() {
        let all = [
            "read_file", "list_dir", "grep", "glob", "edit_file",
            "write_file", "run_command", "git", "todo_write",
            "web_fetch", "remember", "save_skill", "use_skill", "delegate", "delegate_parallel",
        ];
        for mode in Mode::ALL {
            let names = tool_names(mode);
            for tool in all {
                assert!(names.contains(&tool.to_string()), "{} mode should expose {tool}", mode.as_str());
            }
        }
    }
}
