use crate::{
    config::{Config, LlmConfig},
    tools::{
        files::{ListDir, ReadFile, WriteFile},
        git::Git,
        sandbox::Sandbox,
        shell::RunCommand,
    },
};
use anyhow::Result;
use rig::{
    agent::{Agent, AgentBuilder},
    providers::openai::{OpenAI, OpenAIConfig},
};

const SYSTEM_PROMPT: &str = "\
You are devagent, a careful developer assistant working inside one git repository.

Rules:
- Look before you change: use list_dir and read_file to understand the code first.
- Make small, focused changes. Write the complete file when you use write_file.
- After changing code, run the project's tests with run_command and fix failures.
- Do your work on a feature branch (git action `branch`), never on main or master.
- Commit with a clear message (git action `commit`). Only push when the user asked you to.
- If a tool returns an ERROR, read it, adjust, and try again; do not repeat the same call.
- When you are done, reply with a short summary: what you did, what you ran, what is left.
- Never invent file contents or command output. If you are unsure, check with a tool.";

/// The OpenAI-compatible client pointed at LM Studio (or any compatible server).
pub fn client(llm: &LlmConfig) -> OpenAI {
    OpenAIConfig::new(llm.api_key.clone())
        .with_base_url(llm.base_url.clone())
        .client()
}

/// Build an agent confined to `workspace`.
/// `interactive` = a human is at the terminal and can approve a `git push`.
pub fn build(cfg: &Config, workspace: &str, interactive: bool) -> Result<Agent> {
    let sandbox = Sandbox::new(workspace)?;

    let mut preamble = SYSTEM_PROMPT.to_string();
    preamble.push_str(&format!("\n\nWorkspace root: {}", sandbox.root().display()));
    if !cfg.agent.extra_instructions.trim().is_empty() {
        preamble.push_str("\n\n");
        preamble.push_str(cfg.agent.extra_instructions.trim());
    }

    // Chat Completions endpoint (`/v1/chat/completions`), which LM Studio serves.
    let model = client(&cfg.llm).chat(cfg.llm.model.clone());

    let agent = AgentBuilder::new(model)
        .preamble(preamble)
        .temperature(cfg.llm.temperature)
        .default_max_turns(cfg.llm.max_turns)
        .tool(ReadFile(sandbox.clone()))
        .tool(WriteFile(sandbox.clone()))
        .tool(ListDir(sandbox.clone()))
        .tool(RunCommand {
            sandbox: sandbox.clone(),
            allowed: cfg.agent.allowed_commands.clone(),
        })
        .tool(Git { sandbox, interactive })
        .build();
    Ok(agent)
}
