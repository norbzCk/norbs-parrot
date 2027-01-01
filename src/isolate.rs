//! `--isolate`: run the agent in a temporary git worktree on its own branch so
//! the original working tree is never modified until the user accepts changes.

use crate::session;
use anyhow::{anyhow, bail, Context, Result};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct Isolation {
    pub repo_root: PathBuf,
    pub workdir: PathBuf,
    pub branch: String,
    pub base: String,
}

fn git_output(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Result<std::process::Output> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(dir);
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("cannot run git {}", args.join(" ")))?;
    if let Some(bytes) = input {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(bytes)?;
        }
    }
    Ok(child.wait_with_output()?)
}

fn git_ok(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Result<String> {
    let out = git_output(dir, args, input)?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn safe_name(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .collect();
    if cleaned.is_empty() { "repo".into() } else { cleaned }
}

/// Create an isolated worktree under `~/.agent-sandbox/` (or `base` for tests).
pub fn create(workspace: &str) -> Result<Isolation> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("--isolate needs HOME to locate ~/.agent-sandbox"))?;
    create_in(workspace, &home.join(".agent-sandbox"))
}

pub fn create_in(workspace: &str, sandbox_base: &Path) -> Result<Isolation> {
    let expanded = crate::config::expand_tilde(workspace);
    let ws = fs::canonicalize(&expanded)
        .with_context(|| format!("workspace '{workspace}' is not usable"))?;
    let top = git_ok(&ws, &["rev-parse", "--show-toplevel"], None)
        .map_err(|_| anyhow!("--isolate needs a git repository with at least one commit"))?;
    let repo_root = PathBuf::from(top.trim());
    let base = git_ok(&repo_root, &["rev-parse", "HEAD"], None)
        .map_err(|_| anyhow!("--isolate needs a git repository with at least one commit"))?
        .trim()
        .to_string();

    fs::create_dir_all(sandbox_base)
        .with_context(|| format!("cannot create {}", sandbox_base.display()))?;
    let name = safe_name(
        repo_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("repo"),
    );
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let stamp = session::now_secs();
    let suffix = format!("{stamp}-{}-{n}", std::process::id());
    let branch = format!("isolate/{suffix}");
    let workdir = sandbox_base.join(format!("{name}-{suffix}"));

    let out = git_output(
        &repo_root,
        &["worktree", "add", "-b", &branch, &workdir.to_string_lossy()],
        None,
    )?;
    if !out.status.success() {
        bail!(
            "cannot create isolated worktree: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(Isolation { repo_root, workdir, branch, base })
}

impl Isolation {
    fn git(&self, args: &[&str]) -> Result<String> {
        git_ok(&self.workdir, args, None)
    }

    fn changed_files(&self) -> Vec<String> {
        let staged = self.git(&["diff", "--name-only", &self.base]).unwrap_or_default();
        let untracked = self.git(&["ls-files", "--others", "--exclude-standard"]).unwrap_or_default();
        let mut files: Vec<String> = staged
            .lines()
            .chain(untracked.lines())
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        files.sort();
        files.dedup();
        files
    }

    /// A compact status + diff for interactive review.
    pub fn diff(&self, max_lines: usize) -> Result<String> {
        let status = self.git(&["status", "--short"])?;
        let stat = self.git(&["diff", "--stat", &self.base]).unwrap_or_default();
        let diff = self.git(&["diff", &self.base]).unwrap_or_default();
        let mut lines: Vec<String> = Vec::new();
        if !status.trim().is_empty() {
            lines.push("status:".into());
            lines.extend(status.lines().map(|l| format!("  {l}")));
        }
        if !stat.trim().is_empty() {
            lines.push("diff --stat:".into());
            lines.extend(stat.lines().map(|l| format!("  {l}")));
        }
        let diff_lines: Vec<&str> = diff.lines().collect();
        if !diff_lines.is_empty() {
            lines.push(format!("diff {}..worktree:", &self.base[..7.min(self.base.len())]));
            lines.extend(diff_lines.iter().take(max_lines).map(|l| l.to_string()));
            if diff_lines.len() > max_lines {
                lines.push(format!("… {} more diff lines", diff_lines.len() - max_lines));
            }
        }
        let untracked = self.git(&["ls-files", "--others", "--exclude-standard"]).unwrap_or_default();
        if !untracked.trim().is_empty() {
            lines.push("untracked:".into());
            lines.extend(untracked.lines().map(|l| format!("  {l}")));
        }
        if lines.is_empty() {
            Ok("(no changes in the isolated worktree)".into())
        } else {
            Ok(lines.join("\n"))
        }
    }

    fn remove_worktree_and_branch(&self) -> Result<()> {
        let wd = self.workdir.to_string_lossy().to_string();
        let out = git_output(
            &self.repo_root,
            &["worktree", "remove", "--force", "--force", &wd],
            None,
        )?;
        if !out.status.success() && self.workdir.exists() {
            let _ = fs::remove_dir_all(&self.workdir);
            let _ = git_output(&self.repo_root, &["worktree", "prune"], None);
        }
        let _ = git_output(&self.repo_root, &["branch", "-D", &self.branch], None);
        if self.workdir.exists() {
            bail!("could not remove isolated worktree {}", self.workdir.display());
        }
        Ok(())
    }

    /// Apply the worktree's changes (committed or not) onto the original
    /// working tree, then remove the worktree and its branch.
    pub fn accept(&self) -> Result<String> {
        self.git(&["add", "-N", "."])?;
        let patch = git_output(&self.workdir, &["diff", "--binary", &self.base], None)?;
        if !patch.status.success() {
            bail!(
                "cannot build patch from isolated worktree: {}",
                String::from_utf8_lossy(&patch.stderr).trim()
            );
        }
        let files = self.changed_files();
        if !patch.stdout.is_empty() {
            let applied = git_output(&self.repo_root, &["apply", "--binary", "-"], Some(&patch.stdout))?;
            if !applied.status.success() {
                bail!(
                    "could not apply isolated changes to the original repo: {}",
                    String::from_utf8_lossy(&applied.stderr).trim()
                );
            }
        }
        self.remove_worktree_and_branch()?;
        if files.is_empty() {
            Ok("accepted (no file changes); isolated worktree removed".into())
        } else {
            Ok(format!(
                "accepted {} file(s) into {}: {}\nisolated worktree removed",
                files.len(),
                self.repo_root.display(),
                files.join(", ")
            ))
        }
    }

    /// Throw away the worktree and branch; the original repo is untouched.
    pub fn discard(&self) -> Result<String> {
        self.remove_worktree_and_branch()?;
        Ok(format!(
            "discarded isolated worktree {} (branch {} removed)",
            self.workdir.display(),
            self.branch
        ))
    }

    /// Instructions shown when the isolated worktree is kept on exit.
    pub fn instructions(&self) -> String {
        let short = &self.base[..7.min(self.base.len())];
        format!(
            "isolated worktree kept at {}\n  branch:    {} (base {})\n  review:    git -C {} diff {}\n  accept:    git -C {} merge --ff-only {} (after committing in the worktree)\n  discard:   git -C {} worktree remove --force {} && git -C {} branch -D {}",
            self.workdir.display(),
            self.branch,
            short,
            self.workdir.display(),
            short,
            self.repo_root.display(),
            self.branch,
            self.repo_root.display(),
            self.workdir.display(),
            self.repo_root.display(),
            self.branch,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str) -> (PathBuf, PathBuf) {
        let d = std::env::temp_dir().join(format!("np-iso-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        git_ok(&d, &["init", "-q", "-b", "main"], None).unwrap();
        git_ok(&d, &["config", "user.email", "t@example.invalid"], None).unwrap();
        git_ok(&d, &["config", "user.name", "T"], None).unwrap();
        fs::write(d.join("a.txt"), "original\n").unwrap();
        git_ok(&d, &["add", "-A"], None).unwrap();
        git_ok(&d, &["commit", "-q", "-m", "init"], None).unwrap();
        let base = std::env::temp_dir().join(format!("np-iso-base-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        (d, base)
    }

    #[test]
    fn isolates_accepts_and_discards() {
        let (r, base) = repo("accept");
        let iso = create_in(r.to_str().unwrap(), &base).unwrap();
        assert!(iso.workdir.starts_with(&base));
        assert_eq!(fs::read_to_string(iso.workdir.join("a.txt")).unwrap(), "original\n");
        fs::write(iso.workdir.join("a.txt"), "changed\n").unwrap();
        let d = iso.diff(100).unwrap();
        assert!(d.contains("-original"), "diff was: {d}");
        assert!(d.contains("+changed"));
        let msg = iso.accept().unwrap();
        assert!(msg.contains("a.txt"));
        assert_eq!(fs::read_to_string(r.join("a.txt")).unwrap(), "changed\n");
        assert!(!iso.workdir.exists());
        let _ = fs::remove_dir_all(&r);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn discard_leaves_original_untouched() {
        let (r, base) = repo("discard");
        let iso = create_in(r.to_str().unwrap(), &base).unwrap();
        fs::write(iso.workdir.join("a.txt"), "changed\n").unwrap();
        fs::write(iso.workdir.join("new.txt"), "new\n").unwrap();
        iso.discard().unwrap();
        assert_eq!(fs::read_to_string(r.join("a.txt")).unwrap(), "original\n");
        assert!(!r.join("new.txt").exists());
        assert!(!iso.workdir.exists());
        let _ = fs::remove_dir_all(&r);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_non_git_workspace() {
        let d = std::env::temp_dir().join(format!("np-iso-nogit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let base = d.join("sandbox");
        assert!(create_in(d.to_str().unwrap(), &base).is_err());
        let _ = fs::remove_dir_all(&d);
    }
}
