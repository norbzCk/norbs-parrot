use super::{head, sandbox::Sandbox, tail};
use rig::tool::{Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::{convert::Infallible, io::Write};
use tokio::process::Command;

const PROTECTED: &[&str] = &["main", "master"];

/// One git tool with a fixed set of actions, so the model never builds raw
/// git command lines. Pushing needs a human "y" and is refused entirely in
/// unattended (scheduled) runs.
#[derive(Clone)]
pub struct Git {
    pub sandbox: Sandbox,
    pub interactive: bool,
}

#[derive(Deserialize)]
pub struct GitArgs {
    action: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    branch: Option<String>,
}

impl Git {
    async fn git(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new("git")
            .args(args)
            .current_dir(self.sandbox.root())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| format!("could not run git: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if out.status.success() {
            Ok(format!("{stdout}{stderr}").trim().to_string())
        } else {
            Err(format!("git {} failed:\n{}{}", args.join(" "), stdout, stderr).trim().to_string())
        }
    }

    async fn current_branch(&self) -> Result<String, String> {
        self.git(&["rev-parse", "--abbrev-ref", "HEAD"]).await
    }

    async fn confirm(&self, question: String) -> bool {
        tokio::task::spawn_blocking(move || {
            print!("\n>>> {question} [y/N] ");
            std::io::stdout().flush().ok();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).ok();
            line.trim().eq_ignore_ascii_case("y")
        })
        .await
        .unwrap_or(false)
    }

    async fn run(&self, args: GitArgs) -> Result<String, String> {
        match args.action.as_str() {
            "status" => self.git(&["status", "--short", "--branch"]).await,
            "diff" => {
                let stat = self.git(&["diff", "HEAD", "--stat"]).await?;
                let diff = self.git(&["diff", "HEAD"]).await?;
                Ok(format!("{stat}\n\n{}", head(&diff, 12_000)))
            }
            "log" => self.git(&["log", "--oneline", "-n", "10"]).await,
            "branch" => {
                let name = args.branch.ok_or("`branch` action needs the `branch` field")?;
                let valid = !name.is_empty()
                    && !name.starts_with('-')
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_/.".contains(c));
                if !valid {
                    return Err(format!("invalid branch name '{name}'"));
                }
                if PROTECTED.contains(&name.as_str()) {
                    return Err("create a new feature branch, not main/master".into());
                }
                self.git(&["switch", "-c", &name]).await
            }
            "commit" => {
                let msg = args.message.filter(|m| !m.trim().is_empty()).ok_or("`commit` needs a `message`")?;
                let branch = self.current_branch().await?;
                if PROTECTED.contains(&branch.as_str()) {
                    return Err(format!("refusing to commit on '{branch}'; use the `branch` action first"));
                }
                self.git(&["add", "-A"]).await?;
                self.git(&["commit", "-m", &msg]).await
            }
            "push" => {
                let branch = self.current_branch().await?;
                if PROTECTED.contains(&branch.as_str()) || branch == "HEAD" {
                    return Err(format!("refusing to push '{branch}'"));
                }
                if !self.interactive {
                    return Err("pushing is disabled in unattended runs; a human must push".into());
                }
                if !self.confirm(format!("Agent wants to `git push -u origin {branch}`. Allow?")).await {
                    return Ok("The user declined the push. Do not retry; report that it was declined.".into());
                }
                self.git(&["push", "-u", "origin", &branch]).await
            }
            other => Err(format!(
                "unknown action '{other}'. Use: status, diff, log, branch, commit, push"
            )),
        }
    }
}

impl Tool for Git {
    const NAME: &'static str = "git";
    type Args = GitArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Git operations in the workspace. Actions: \
         `status`; `diff` (changes vs HEAD); `log` (last 10 commits); \
         `branch` (create and switch to a new feature branch, needs `branch`); \
         `commit` (stage everything and commit, needs `message`; never on main/master); \
         `push` (pushes the current branch; asks the human to confirm)."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["status", "diff", "log", "branch", "commit", "push"] },
                "message": { "type": "string", "description": "commit message (commit action)" },
                "branch": { "type": "string", "description": "new branch name (branch action)" }
            },
            "required": ["action"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        Ok(match self.run(args).await {
            Ok(text) if text.is_empty() => "(no output)".into(),
            Ok(text) => tail(&text, 12_000),
            Err(e) => format!("ERROR: {e}"),
        })
    }
}
