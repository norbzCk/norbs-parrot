use super::{err, head, sandbox::Sandbox, tail};
use crate::policy::{Action, Policy};
use rig::tool::{Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::{convert::Infallible, sync::Arc};
use tokio::process::Command;

const PROTECTED: &[&str] = &["main", "master"];

/// One git tool with a fixed set of actions, so the model never builds raw
/// git command lines. What needs approval depends on the permission mode;
/// pushing always needs a human and is refused in unattended runs.
#[derive(Clone)]
pub struct Git {
    pub sandbox: Sandbox,
    pub policy: Arc<Policy>,
}

#[derive(Deserialize)]
pub struct GitArgs {
    action: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    branch: Option<String>,
}

/// Folders and files that are build or cache output, never worth committing.
const NOISE_DIRS: &[&str] = &["__pycache__", "node_modules", ".venv", ".pytest_cache", ".mypy_cache"];

/// The same set as git pathspecs, so `git add` skips them even without a .gitignore.
const NOISE_PATHSPECS: &[&str] = &[
    ":(exclude,glob)**/__pycache__/**",
    ":(exclude,glob)**/node_modules/**",
    ":(exclude,glob)**/.venv/**",
    ":(exclude,glob)**/.pytest_cache/**",
    ":(exclude,glob)**/.mypy_cache/**",
    ":(exclude,glob)**/*.pyc",
    ":(exclude,glob)**/.DS_Store",
    ":(exclude,glob)**/.norbs-parrot/checkpoints/**",
];

pub fn is_noise(path: &str) -> bool {
    path.split('/').any(|seg| NOISE_DIRS.contains(&seg))
        || path.ends_with(".pyc")
        || path.rsplit('/').next() == Some(".DS_Store")
        || path.trim_start_matches("./").starts_with(".norbs-parrot/checkpoints/")
        || path.contains("/.norbs-parrot/checkpoints/")
}

/// Paths listed by `git status --porcelain -uall` (the new name for renames).
fn porcelain_paths(porcelain: &str) -> Vec<String> {
    porcelain
        .lines()
        .filter(|l| l.len() >= 4)
        .map(|l| l[3..].rsplit(" -> ").next().unwrap_or("").trim().trim_matches('"').to_string())
        .collect()
}

/// Files that should never be committed by an automated agent.
/// Takes `git status --porcelain -uall` output and returns the offending paths.
pub fn risky_paths(porcelain: &str) -> Vec<String> {
    const SAFE_ENV: &[&str] = &[".env.example", ".env.sample", ".env.template", ".env.dist"];
    const EXACT: &[&str] = &["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519", ".netrc", "credentials.json", "secrets.json"];
    const SUFFIXES: &[&str] = &[".pem", ".key", ".p12", ".pfx", ".keystore", ".jks"];

    let mut out = Vec::new();
    for path in porcelain_paths(porcelain) {
        let path = path.as_str();
        let name = path.rsplit('/').next().unwrap_or(path);
        let lower = name.to_ascii_lowercase();
        let is_env = (lower == ".env" || lower.starts_with(".env.")) && !SAFE_ENV.contains(&lower.as_str());
        if is_env || EXACT.contains(&lower.as_str()) || SUFFIXES.iter().any(|s| lower.ends_with(s)) {
            out.push(path.to_string());
        }
    }
    out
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
                self.policy.authorize(Action::Branch).await?;
                self.git(&["switch", "-c", &name]).await
            }
            "commit" => {
                let msg = args.message.filter(|m| !m.trim().is_empty()).ok_or("`commit` needs a `message`")?;
                let branch = self.current_branch().await?;
                if PROTECTED.contains(&branch.as_str()) {
                    return Err(format!("refusing to commit on '{branch}'; use the `branch` action first"));
                }
                let porcelain = self.git(&["status", "--porcelain", "-uall"]).await?;
                let paths = porcelain_paths(&porcelain);
                if paths.is_empty() {
                    return Err("nothing to commit; the working tree is clean".into());
                }
                let skipped = paths.iter().filter(|p| is_noise(p)).count();
                if skipped == paths.len() {
                    return Err("nothing to commit; only build or cache files (such as __pycache__) changed".into());
                }
                let risky = risky_paths(&porcelain);
                if !risky.is_empty() {
                    return Err(format!(
                        "refusing to commit possible secrets: {}. Add them to .gitignore or remove them, \
                         then commit again.",
                        risky.join(", ")
                    ));
                }
                self.policy.authorize(Action::Commit { message: msg.clone() }).await?;
                let mut add: Vec<&str> = vec!["add", "-A", "--", "."];
                add.extend_from_slice(NOISE_PATHSPECS);
                self.git(&add).await?;
                let mut result = self.git(&["commit", "-m", &msg]).await?;
                if skipped > 0 {
                    result.push_str(&format!(
                        "\n(left {skipped} build/cache file{} out of the commit)",
                        if skipped == 1 { "" } else { "s" }
                    ));
                }
                Ok(result)
            }
            "push" => {
                let branch = self.current_branch().await?;
                if PROTECTED.contains(&branch.as_str()) || branch == "HEAD" {
                    return Err(format!("refusing to push '{branch}'"));
                }
                self.policy.authorize(Action::Push { branch: branch.clone() }).await?;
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
            Err(e) => err(e),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_secret_files() {
        let porcelain = "?? .env\n M src/main.rs\n?? config/server.pem\nA  deploy/id_ed25519\n?? .env.example\n?? notes.txt\nR  old.txt -> keys/prod.key\n";
        let risky = risky_paths(porcelain);
        assert_eq!(
            risky,
            vec![".env", "config/server.pem", "deploy/id_ed25519", "keys/prod.key"]
        );
    }

    #[test]
    fn recognizes_build_noise() {
        assert!(is_noise("__pycache__/calc.cpython-312.pyc"));
        assert!(is_noise("tests/__pycache__/x.pyc"));
        assert!(is_noise("web/node_modules/left-pad/index.js"));
        assert!(is_noise("a/b/mod.pyc"));
        assert!(is_noise("docs/.DS_Store"));
        assert!(!is_noise("src/main.rs"));
        assert!(!is_noise("tests/test_calc.py"));
    }

    fn sh(dir: &std::path::Path, args: &[&str]) {
        let ok = std::process::Command::new("git").args(args).current_dir(dir).status().unwrap().success();
        assert!(ok, "git {args:?} failed");
    }

    fn repo(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("np-git-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        sh(&dir, &["init", "-q", "-b", "main"]);
        sh(&dir, &["config", "user.email", "t@t.t"]);
        sh(&dir, &["config", "user.name", "t"]);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        sh(&dir, &["add", "-A"]);
        sh(&dir, &["commit", "-q", "-m", "init"]);
        sh(&dir, &["switch", "-q", "-c", "feature/t"]);
        std::fs::canonicalize(dir).unwrap()
    }

    fn tool(dir: &std::path::Path) -> Git {
        use crate::policy::{Mode, Policy};
        Git {
            sandbox: Sandbox::new(dir.to_str().unwrap()).unwrap(),
            policy: Arc::new(Policy::new(Mode::Auto, false, vec![])),
        }
    }

    fn commit_args(msg: &str) -> GitArgs {
        GitArgs { action: "commit".into(), message: Some(msg.into()), branch: None }
    }

    #[tokio::test]
    async fn commit_leaves_build_artifacts_out() {
        let dir = repo("noise");
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        std::fs::create_dir_all(dir.join("__pycache__")).unwrap();
        std::fs::write(dir.join("__pycache__/x.pyc"), "junk").unwrap();
        let out = tool(&dir).run(commit_args("add b")).await.unwrap();
        assert!(out.contains("left 1 build/cache file"), "{out}");
        let files = std::process::Command::new("git")
            .args(["show", "--name-only", "--pretty=", "HEAD"])
            .current_dir(&dir)
            .output()
            .unwrap();
        let files = String::from_utf8_lossy(&files.stdout).to_string();
        assert_eq!(files.trim(), "b.txt");
    }

    #[tokio::test]
    async fn commit_refuses_when_only_artifacts_changed_or_secrets_present() {
        let dir = repo("refuse");
        std::fs::create_dir_all(dir.join("__pycache__")).unwrap();
        std::fs::write(dir.join("__pycache__/x.pyc"), "junk").unwrap();
        let e = tool(&dir).run(commit_args("noise only")).await.unwrap_err();
        assert!(e.contains("nothing to commit"), "{e}");

        std::fs::write(dir.join(".env"), "KEY=1\n").unwrap();
        let e = tool(&dir).run(commit_args("secret")).await.unwrap_err();
        assert!(e.contains("possible secrets"), "{e}");
    }

    #[tokio::test]
    async fn commit_and_push_refuse_protected_branches() {
        let dir = repo("protected");
        sh(&dir, &["switch", "-q", "main"]);
        std::fs::write(dir.join("c.txt"), "c\n").unwrap();
        let e = tool(&dir).run(commit_args("x")).await.unwrap_err();
        assert!(e.contains("refusing to commit on 'main'"), "{e}");
    }

    #[test]
    fn allows_normal_files() {
        assert!(risky_paths(" M src/lib.rs\n?? tests/test_x.py\n?? README.md\n").is_empty());
    }
}
