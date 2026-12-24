use super::{de_args, err, sandbox::Sandbox, tail};
use crate::policy::{Action, Policy};
use rig::tool::{Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::{convert::Infallible, sync::Arc, time::Duration};
use tokio::process::Command;

const TIMEOUT: Duration = Duration::from_secs(180);
const MAX_OUTPUT: usize = 8_000;

/// Runs one allowlisted program (no shell, so no pipes, `&&`, or `$(...)`).
#[derive(Clone)]
pub struct RunCommand {
    pub sandbox: Sandbox,
    pub allowed: Vec<String>,
    pub policy: Arc<Policy>,
}

#[derive(Deserialize)]
pub struct RunArgs {
    program: String,
    #[serde(default, deserialize_with = "de_args")]
    args: Vec<String>,
}

/// Arguments that point outside the workspace are refused. This is a safety
/// net for honest mistakes, not a security boundary: a program such as python3
/// can still open any path from inside its own code.
fn path_escape(arg: &str) -> Option<String> {
    if arg.starts_with('/') {
        return Some(format!("'{arg}' is an absolute path; use paths relative to the workspace"));
    }
    if arg.contains('/') && arg.split('/').any(|seg| seg == "..") {
        return Some(format!("'{arg}' goes outside the workspace with '..'"));
    }
    None
}

/// Environment variables that look like credentials are not passed to commands.
fn is_secret_env(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"]
        .iter()
        .any(|w| n.contains(w))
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
            return Ok(err(format!(
                "'{}' is not allowed. Allowed: {}",
                args.program,
                self.allowed.join(", ")
            )));
        }
        // Git has its own tool with approval, branch rules and a secrets check.
        if args.program == "git" {
            return Ok(err("use the `git` tool for git operations"));
        }
        if let Some(reason) = args.args.iter().find_map(|a| path_escape(a)) {
            return Ok(err(reason));
        }

        let line = std::iter::once(args.program.as_str())
            .chain(args.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        let cwd = self.sandbox.root().to_string_lossy().to_string();
        if let Err(msg) = self.policy.authorize(Action::Command { line, cwd }).await {
            return Ok(err(msg));
        }

        let mut cmd = Command::new(&args.program);
        cmd.args(&args.args)
            .current_dir(self.sandbox.root())
            .kill_on_drop(true);
        for (name, _) in std::env::vars() {
            if is_secret_env(&name) {
                cmd.env_remove(name);
            }
        }

        Ok(match tokio::time::timeout(TIMEOUT, cmd.output()).await {
            Err(_) => err(format!("timed out after {}s and was killed", TIMEOUT.as_secs())),
            Ok(Err(e)) => err(format!("could not start '{}': {e}", args.program)),
            Ok(Ok(out)) => format!(
                "exit code: {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
                out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "none".into()),
                tail(&String::from_utf8_lossy(&out.stdout), MAX_OUTPUT),
                tail(&String::from_utf8_lossy(&out.stderr), MAX_OUTPUT),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_args_accept_string_or_array() {
        let a: RunArgs =
            serde_json::from_str(r#"{"program":"python3","args":"-m unittest -v"}"#).unwrap();
        assert_eq!(a.args, vec!["-m", "unittest", "-v"]);
        let b: RunArgs =
            serde_json::from_str(r#"{"program":"python3","args":["-m","unittest"]}"#).unwrap();
        assert_eq!(b.args, vec!["-m", "unittest"]);
        let c: RunArgs = serde_json::from_str(r#"{"program":"ls"}"#).unwrap();
        assert!(c.args.is_empty());
    }

    #[test]
    fn refuses_paths_outside_workspace() {
        assert!(path_escape("/etc/passwd").is_some());
        assert!(path_escape("../secret").is_some());
        assert!(path_escape("a/../../b").is_some());
        assert!(path_escape("src/main.rs").is_none());
        assert!(path_escape("--flag").is_none());
        assert!(path_escape("a..b").is_none());
    }

    #[test]
    fn detects_secret_looking_env_vars() {
        assert!(is_secret_env("OPENAI_API_KEY"));
        assert!(is_secret_env("github_token"));
        assert!(is_secret_env("DB_PASSWORD"));
        assert!(!is_secret_env("PATH"));
        assert!(!is_secret_env("HOME"));
    }
}
