use super::{sandbox::Sandbox, tail};
use rig::tool::{Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::{convert::Infallible, time::Duration};
use tokio::process::Command;

const TIMEOUT: Duration = Duration::from_secs(180);
const MAX_OUTPUT: usize = 8_000;

/// Runs one allowlisted program (no shell, so no pipes, `&&`, or `$(...)`).
#[derive(Clone)]
pub struct RunCommand {
    pub sandbox: Sandbox,
    pub allowed: Vec<String>,
}

#[derive(Deserialize)]
pub struct RunArgs {
    program: String,
    #[serde(default)]
    args: Vec<String>,
}

impl Tool for RunCommand {
    const NAME: &'static str = "run_command";
    type Args = RunArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        format!(
            "Run a program in the workspace and return its exit code, stdout and stderr. \
             Give the program and its arguments separately, e.g. program=\"cargo\", \
             args=[\"test\"]. No shell features. Allowed programs: {}.",
            self.allowed.join(", ")
        )
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "program": { "type": "string", "description": "program name, e.g. cargo" },
                "args": { "type": "array", "items": { "type": "string" } }
            },
            "required": ["program"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        if !self.allowed.iter().any(|a| a == &args.program) {
            return Ok(format!(
                "ERROR: '{}' is not allowed. Allowed: {}",
                args.program,
                self.allowed.join(", ")
            ));
        }
        // Git has its own tool with push confirmation and branch rules.
        if args.program == "git" {
            return Ok("ERROR: use the `git` tool for git operations".into());
        }

        let child = Command::new(&args.program)
            .args(&args.args)
            .current_dir(self.sandbox.root())
            .kill_on_drop(true)
            .output();

        Ok(match tokio::time::timeout(TIMEOUT, child).await {
            Err(_) => format!("ERROR: timed out after {}s and was killed", TIMEOUT.as_secs()),
            Ok(Err(e)) => format!("ERROR: could not start '{}': {e}", args.program),
            Ok(Ok(out)) => format!(
                "exit code: {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
                out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "none".into()),
                tail(&String::from_utf8_lossy(&out.stdout), MAX_OUTPUT),
                tail(&String::from_utf8_lossy(&out.stderr), MAX_OUTPUT),
            ),
        })
    }
}
