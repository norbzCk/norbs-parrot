use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::Path;

use crate::policy::Mode;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub llm: LlmConfig,
    pub agent: AgentConfig,
    #[serde(default)]
    pub jobs: Vec<JobConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    /// Rough cap on the conversation sent to the model, in characters
    /// (about 4 characters per token). Oldest whole turns are dropped to fit.
    #[serde(default = "default_history_budget")]
    pub history_budget_chars: usize,
    /// Hard cap on tokens generated per model call.
    #[serde(default = "default_max_response_tokens")]
    pub max_response_tokens: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    pub workspace: String,
    pub allowed_commands: Vec<String>,
    #[serde(default)]
    pub extra_instructions: String,
    /// plan | ask | auto-edit | auto
    #[serde(default = "default_mode")]
    pub mode: String,
    /// Command prefixes that never need approval, e.g. "cargo test".
    #[serde(default = "default_auto_commands")]
    pub auto_approve_commands: Vec<String>,
    /// If the model replies with code but calls no tool, send one short nudge.
    #[serde(default = "default_nudge")]
    pub nudge_on_no_tools: bool,
    /// Run chat/run in an isolated git worktree under ~/.agent-sandbox/.
    #[serde(default)]
    pub isolate: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JobConfig {
    pub name: String,
    pub cron: String,
    pub prompt: String,
    pub workspace: Option<String>,
    /// Scheduled runs are unattended, so they cannot ask for approval.
    /// Defaults to "plan" (read-only, plus trusted test/check commands).
    pub mode: Option<String>,
}

fn default_temperature() -> f64 {
    0.2
}
fn default_max_turns() -> usize {
    8
}
fn default_history_budget() -> usize {
    24_000
}
fn default_max_response_tokens() -> u64 {
    2048
}
fn default_mode() -> String {
    "ask".into()
}
fn default_nudge() -> bool {
    true
}
fn default_auto_commands() -> Vec<String> {
    [
        "ls",
        "cat",
        "grep",
        "pytest",
        "python3 -m unittest",
        "python3 -m pytest",
        "cargo test",
        "cargo check",
        "cargo clippy",
        "npm test",
        "npm run test",
        "pnpm test",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config file {}", path.display()))?;
        let cfg: Config = toml::from_str(&text)
            .with_context(|| format!("invalid config in {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        if self.llm.max_response_tokens == 0 {
            bail!("[llm] max_response_tokens must be greater than 0");
        }
        if let Err(e) = self.agent.mode.parse::<Mode>() {
            bail!("[agent] mode: {e}");
        }
        for job in &self.jobs {
            if let Some(m) = &job.mode {
                if let Err(e) = m.parse::<Mode>() {
                    bail!("job '{}' mode: {e}", job.name);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_config_parses_and_validates() {
        let cfg: Config = toml::from_str(include_str!("../config.toml")).expect("config.toml must parse");
        cfg.validate().expect("config.toml must validate");
        assert!(cfg.agent.auto_approve_commands.contains(&"cargo test".to_string()));
        assert_eq!(cfg.jobs[0].mode.as_deref(), Some("plan"));
    }

    #[test]
    fn minimal_config_gets_safe_defaults() {
        let cfg: Config = toml::from_str(
            r#"
            [llm]
            base_url = "http://x/v1"
            api_key = "k"
            model = "m"
            [agent]
            workspace = "."
            allowed_commands = ["ls"]
            "#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.agent.mode, "ask", "the default mode must be the safe one");
        assert!(cfg.agent.nudge_on_no_tools, "nudge is on by default");
        assert!(!cfg.agent.isolate, "isolation is off by default");
        assert_eq!(cfg.llm.history_budget_chars, 24_000);
        assert_eq!(cfg.llm.max_response_tokens, 2048);
        assert!(cfg.jobs.is_empty());
    }

    #[test]
    fn zero_max_response_tokens_is_rejected() {
        let cfg: Config = toml::from_str(
            r#"
            [llm]
            base_url = "http://x/v1"
            api_key = "k"
            model = "m"
            max_response_tokens = 0
            [agent]
            workspace = "."
            allowed_commands = []
            "#,
        )
        .unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("max_response_tokens"));
    }

    #[test]
    fn invalid_mode_is_rejected() {
        let cfg: Config = toml::from_str(
            r#"
            [llm]
            base_url = "http://x/v1"
            api_key = "k"
            model = "m"
            [agent]
            workspace = "."
            allowed_commands = []
            mode = "yolo"
            "#,
        )
        .unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("unknown mode"));
    }
}
