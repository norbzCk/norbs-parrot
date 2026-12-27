use crate::{
    checkpoint::CheckpointStore,
    config::{Config, LlmConfig},
    policy::{Mode, Policy},
    tools::{
        files::{EditFile, ListDir, ReadFile, WriteFile},
        git::Git,
        sandbox::Sandbox,
        search::{GlobFiles, Grep},
        shell::RunCommand,
        todo::{TodoStore, TodoWrite},
    },
};
use anyhow::Result;
use rig::{
    agent::{
        Agent, AgentBuilder, AgentHook, HookContext, InvalidToolCallAction, InvalidToolCallContext,
        InvalidToolCallReason,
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
) -> Result<Agent> {
    let sandbox = Sandbox::new(workspace)?;
    let preamble = preamble(cfg, sandbox.root(), policy.mode());

    // Chat Completions endpoint (`/v1/chat/completions`), which LM Studio serves.
    let model = client(&cfg.llm).chat(cfg.llm.model.clone());

    // Always register the full toolset; the policy decides what is allowed in
    // the current mode, so the model never loses an ability just by switching modes.
    Ok(AgentBuilder::new(model)
        .add_hook(MalformedArgsHook)
        .preamble(preamble)
        .temperature(cfg.llm.temperature)
        .max_tokens(cfg.llm.max_response_tokens)
        .default_max_turns(cfg.llm.max_turns)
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
            checkpoints,
        })
        .tool(RunCommand {
            sandbox: sandbox.clone(),
            allowed: cfg.agent.allowed_commands.clone(),
            policy: policy.clone(),
        })
        .tool(Git { sandbox, policy })
        .tool(TodoWrite { store: todos })
        .build())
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
        let agent = build(
            &cfg,
            d.to_str().unwrap(),
            policy,
            crate::tools::todo::new_store(vec![]),
            CheckpointStore::new(&d),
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
    fn every_mode_exposes_the_full_toolset() {
        let all = [
            "read_file", "list_dir", "grep", "glob", "edit_file",
            "write_file", "run_command", "git", "todo_write",
        ];
        for mode in Mode::ALL {
            let names = tool_names(mode);
            for tool in all {
                assert!(names.contains(&tool.to_string()), "{} mode should expose {tool}", mode.as_str());
            }
        }
    }
}
