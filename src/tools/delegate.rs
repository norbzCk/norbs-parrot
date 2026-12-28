//! `delegate`: read-only isolated subagents for exploration and review.

use super::err;
use crate::{agent, config::Config, profile::ModelState, run, tools::sandbox::Sandbox};
use rig::tool::{Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::{
    convert::Infallible,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

const MAX_SUMMARY_BYTES: usize = 3_000;
static CHILD_COUNTER: AtomicUsize = AtomicUsize::new(1);

#[derive(Clone)]
pub struct Delegate {
    pub cfg: Config,
    pub workspace: PathBuf,
    pub model_state: Arc<ModelState>,
}

#[derive(Deserialize)]
pub struct DelegateArgs {
    task: String,
    #[serde(default)]
    role: Option<String>,
}

impl Tool for Delegate {
    const NAME: &'static str = "delegate";
    type Args = DelegateArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Run a read-only subagent (role explore or review) on a focused task; returns a short summary.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "task": { "type": "string", "description": "focused question or review request" },
                "role": { "type": "string", "enum": ["explore", "review"], "description": "default explore" }
            },
            "required": ["task"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let role = args.role.as_deref().unwrap_or("explore").trim().to_ascii_lowercase();
        if !matches!(role.as_str(), "explore" | "review") {
            return Ok(err(format!("unknown delegate role '{role}'; use explore or review")));
        }
        if args.task.trim().is_empty() {
            return Ok(err("delegate task must not be empty"));
        }
        let sandbox = match Sandbox::new(&self.workspace.to_string_lossy()) {
            Ok(s) => s,
            Err(e) => return Ok(err(format!("delegate workspace error: {e}"))),
        };
        let sub_agent = match agent::build_subagent(&self.cfg, sandbox.root(), &role, &self.model_state) {
            Ok(a) => a,
            Err(e) => return Ok(err(format!("could not build subagent: {e}"))),
        };
        let parent = self.model_state.session().unwrap_or_default();
        let n = CHILD_COUNTER.fetch_add(1, Ordering::Relaxed);
        let session = format!("{parent}-sub-{n}");
        let active = self
            .cfg
            .agents
            .subagent_profile
            .as_deref()
            .and_then(|name| self.model_state.profile(name))
            .unwrap_or_else(|| self.model_state.active_profile());
        let meta = run::RunMeta {
            session,
            prompt: args.task.clone(),
            workspace: sandbox.root().to_string_lossy().to_string(),
            mode: "plan".into(),
            model: active.model.clone(),
            profile: active.name.clone(),
            job: None,
            parent: if parent.is_empty() { None } else { Some(parent) },
        };
        let opts = run::RunOptions {
            mode: crate::policy::Mode::Plan,
            nudge_on_no_tools: false,
            max_turns: Some(6),
            checkpoints: None,
            model_state: None,
        };
        let mut consumer = run::SilentConsumer;
        match run::execute(&sub_agent, &args.task, Vec::new(), &meta, &mut consumer, &opts).await {
            Ok(result) => {
                let output = if result.output.trim().is_empty() {
                    "(subagent returned no summary)".to_string()
                } else {
                    result.output.trim().to_string()
                };
                let mut text = format!(
                    "↳ {role} subagent ({} turn(s), {} tool call(s)):\n{}",
                    result.turns, result.tool_calls, output
                );
                if text.len() > MAX_SUMMARY_BYTES {
                    let marker = "\n[... summary truncated ...]";
                    let mut keep = MAX_SUMMARY_BYTES.saturating_sub(marker.len());
                    while keep > 0 && !text.is_char_boundary(keep) {
                        keep -= 1;
                    }
                    text.truncate(keep);
                    text.push_str(marker);
                }
                Ok(text)
            }
            Err(e) => Ok(err(format!("delegate {role} failed: {}", crate::redact::scrub_str(&e.to_string())))),
        }
    }
}
