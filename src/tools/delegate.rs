//! `delegate` and `delegate_parallel`: focused subagents for exploration,
//! review and test-writing. Read-only roles stay read-only; the tests role can
//! write tests under the shared parent policy and checkpoints. Subagents never
//! receive delegate tools, so they cannot recurse.

use super::err;
use crate::{
    agent,
    checkpoint::CheckpointStore,
    config::Config,
    policy::{Mode, Policy},
    profile::ModelState,
    run,
    tools::sandbox::Sandbox,
};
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
const MAX_PARALLEL_BYTES: usize = 12_000;
const MAX_PARALLEL_TASKS: usize = 4;
const MAX_TASK_CHARS: usize = 4_000;
static CHILD_COUNTER: AtomicUsize = AtomicUsize::new(1);

pub fn normalize_role(raw: Option<&str>) -> Result<&'static str, String> {
    let role = raw.unwrap_or("explore").trim().to_ascii_lowercase();
    match role.as_str() {
        "explore" => Ok("explore"),
        "review" => Ok("review"),
        "tests" | "test" | "write" | "writer" => Ok("tests"),
        "" => Ok("explore"),
        other => Err(format!(
            "unknown role '{other}'; use explore, review or tests"
        )),
    }
}

fn cap_bytes(text: &str, max: usize, marker: &str) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut keep = max.saturating_sub(marker.len());
    while keep > 0 && !text.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{}", &text[..keep], marker)
}

#[derive(Clone)]
pub struct Delegate {
    pub cfg: Config,
    pub workspace: PathBuf,
    pub model_state: Arc<ModelState>,
    pub policy: Arc<Policy>,
    pub checkpoints: CheckpointStore,
}

#[derive(Deserialize)]
pub struct DelegateArgs {
    task: String,
    #[serde(default)]
    role: Option<String>,
}

#[derive(Clone, Deserialize)]
struct ParallelTask {
    task: String,
    #[serde(default)]
    role: Option<String>,
}

#[derive(Deserialize)]
pub struct ParallelDelegateArgs {
    tasks: Vec<ParallelTask>,
}

fn validate_parallel_tasks(
    tasks: Vec<ParallelTask>,
) -> Result<Vec<(String, &'static str)>, String> {
    if tasks.is_empty() {
        return Err("tasks must contain at least one subagent task".into());
    }
    if tasks.len() > MAX_PARALLEL_TASKS {
        return Err(format!(
            "too many parallel subagents ({}; max {MAX_PARALLEL_TASKS})",
            tasks.len()
        ));
    }
    let mut out = Vec::with_capacity(tasks.len());
    let mut writers = 0usize;
    for t in tasks {
        let task = t.task.trim().to_string();
        if task.is_empty() {
            return Err("each parallel subagent task must not be empty".into());
        }
        if task.chars().count() > MAX_TASK_CHARS {
            return Err(format!(
                "a parallel subagent task is too long (max {MAX_TASK_CHARS} chars)"
            ));
        }
        let role = normalize_role(t.role.as_deref())?;
        if role == "tests" {
            writers += 1;
        }
        out.push((task, role));
    }
    if writers > 1 {
        return Err(
            "only one tests/writing subagent may run at a time; run additional writers separately"
                .into(),
        );
    }
    Ok(out)
}

async fn run_child(
    cfg: Config,
    workspace: PathBuf,
    role: &'static str,
    task: String,
    model_state: Arc<ModelState>,
    policy: Arc<Policy>,
    checkpoints: CheckpointStore,
) -> Result<String, String> {
    if task.trim().is_empty() {
        return Err("delegate task must not be empty".into());
    }
    let sandbox = Sandbox::new(&workspace.to_string_lossy())
        .map_err(|e| format!("delegate workspace error: {e}"))?;
    let sub_agent = agent::build_subagent(
        &cfg,
        sandbox.root(),
        role,
        &model_state,
        policy.clone(),
        checkpoints.clone(),
    )
    .map_err(|e| format!("could not build subagent: {e}"))?;
    let parent = model_state.session().unwrap_or_default();
    let n = CHILD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let session = if parent.is_empty() {
        format!("sub-{n}")
    } else {
        format!("{parent}-sub-{n}")
    };
    let active = cfg
        .agents
        .subagent_profile
        .as_deref()
        .and_then(|name| model_state.profile(name))
        .unwrap_or_else(|| model_state.active_profile());
    let mode = if role == "tests" { policy.mode() } else { Mode::Plan };
    let meta = run::RunMeta {
        session,
        prompt: task.clone(),
        workspace: sandbox.root().to_string_lossy().to_string(),
        mode: mode.as_str().into(),
        model: active.model.clone(),
        profile: active.name.clone(),
        job: None,
        parent: if parent.is_empty() { None } else { Some(parent) },
    };
    let opts = run::RunOptions {
        mode,
        nudge_on_no_tools: false,
        max_turns: Some(6),
        checkpoints: if role == "tests" { Some(checkpoints) } else { None },
        model_state: None,
    };
    let mut consumer = run::SilentConsumer;
    let result = run::execute(&sub_agent, &task, Vec::new(), &meta, &mut consumer, &opts)
        .await
        .map_err(|e| format!("delegate {role} failed: {}", crate::redact::scrub_str(&e.to_string())))?;
    let output = if result.output.trim().is_empty() {
        "(subagent returned no summary)".to_string()
    } else {
        result.output.trim().to_string()
    };
    let text = format!(
        "↳ {role} subagent ({} turn(s), {} tool call(s)):\n{}",
        result.turns, result.tool_calls, output
    );
    Ok(cap_bytes(&text, MAX_SUMMARY_BYTES, "\n[... summary truncated ...]"))
}

impl Tool for Delegate {
    const NAME: &'static str = "delegate";
    type Args = DelegateArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Run one subagent on a focused task; roles explore/review are read-only, tests writes tests. Returns a short summary.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "task": { "type": "string", "description": "focused question or task" },
                "role": { "type": "string", "enum": ["explore", "review", "tests"], "description": "default explore" }
            },
            "required": ["task"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let role = match normalize_role(args.role.as_deref()) {
            Ok(r) => r,
            Err(e) => return Ok(err(e)),
        };
        match run_child(
            self.cfg.clone(),
            self.workspace.clone(),
            role,
            args.task,
            self.model_state.clone(),
            self.policy.clone(),
            self.checkpoints.clone(),
        )
        .await
        {
            Ok(text) => Ok(text),
            Err(e) => Ok(err(e)),
        }
    }
}

#[derive(Clone)]
pub struct ParallelDelegate {
    pub cfg: Config,
    pub workspace: PathBuf,
    pub model_state: Arc<ModelState>,
    pub policy: Arc<Policy>,
    pub checkpoints: CheckpointStore,
}

impl Tool for ParallelDelegate {
    const NAME: &'static str = "delegate_parallel";
    type Args = ParallelDelegateArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Run up to 4 subagents concurrently (explore/review read-only, at most one tests writer). Returns combined summaries.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "tasks": {
                    "type": "array",
                    "maxItems": MAX_PARALLEL_TASKS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "task": { "type": "string", "description": "focused question or task" },
                            "role": { "type": "string", "enum": ["explore", "review", "tests"], "description": "default explore" }
                        },
                        "required": ["task"]
                    }
                }
            },
            "required": ["tasks"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let tasks = match validate_parallel_tasks(args.tasks) {
            Ok(t) => t,
            Err(e) => return Ok(err(e)),
        };
        let futures = tasks.into_iter().map(|(task, role)| {
            let cfg = self.cfg.clone();
            let workspace = self.workspace.clone();
            let model_state = self.model_state.clone();
            let policy = self.policy.clone();
            let checkpoints = self.checkpoints.clone();
            async move {
                let result = run_child(
                    cfg,
                    workspace,
                    role,
                    task,
                    model_state,
                    policy,
                    checkpoints,
                )
                .await;
                (role, result)
            }
        });
        let results = futures::future::join_all(futures).await;
        let mut text = format!("↳ parallel: {} subagent(s) ran concurrently", results.len());
        for (i, (role, result)) in results.into_iter().enumerate() {
            text.push_str(&format!("\n\n### {}. {role}\n", i + 1));
            match result {
                Ok(summary) => text.push_str(&summary),
                Err(e) => text.push_str(&format!("ERROR: {e}")),
            }
        }
        Ok(cap_bytes(
            &text,
            MAX_PARALLEL_BYTES,
            "\n[... parallel summaries truncated ...]",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(text: &str, role: Option<&str>) -> ParallelTask {
        ParallelTask { task: text.into(), role: role.map(str::to_string) }
    }

    #[test]
    fn roles_normalize_and_reject_unknown() {
        assert_eq!(normalize_role(None).unwrap(), "explore");
        assert_eq!(normalize_role(Some("Review")).unwrap(), "review");
        assert_eq!(normalize_role(Some("write")).unwrap(), "tests");
        assert!(normalize_role(Some("admin")).is_err());
    }

    #[test]
    fn parallel_validation_caps_count_and_writers() {
        assert!(validate_parallel_tasks(vec![]).is_err());
        assert!(validate_parallel_tasks(vec![task("  ", None)]).is_err());
        let four: Vec<_> = (0..5).map(|i| task(&format!("t{i}"), None)).collect();
        assert!(validate_parallel_tasks(four[..4].to_vec()).is_ok());
        assert!(validate_parallel_tasks(four).is_err());
        assert!(validate_parallel_tasks(vec![task("a", Some("tests")), task("b", Some("write"))]).is_err());
        let ok = validate_parallel_tasks(vec![task("write", Some("tests")), task("check", Some("review"))]).unwrap();
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0].1, "tests");
        assert_eq!(ok[1].1, "review");
    }
}
