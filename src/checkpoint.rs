//! Per-run file snapshots taken before `edit_file` / `write_file`, so a user can
//! undo agent changes even without git. Snapshots live under
//! `<workspace>/.norbs-parrot/checkpoints/<run-id>/<n>/<path>` and are excluded
//! from git status through the repo's local `.git/info/exclude`.

use crate::{runlog, session, tools::sandbox::Sandbox};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::HashSet,
    fs,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);
const IGNORE_LINE: &str = ".norbs-parrot/checkpoints/";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointEntry {
    pub run_id: String,
    pub n: usize,
    pub path: String,
    pub existed: bool,
    #[serde(default)]
    pub backup: Option<String>,
    pub ts: u64,
}

struct State {
    root: PathBuf,
    current_run: Option<String>,
    current_session: String,
    current_seen: HashSet<String>,
    next_n: usize,
    history: Vec<CheckpointEntry>,
}

#[derive(Clone)]
pub struct CheckpointStore {
    inner: Arc<Mutex<State>>,
}

fn lock(inner: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

fn normalize_rel(rel: &str) -> Result<String, String> {
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(format!("'{rel}' is absolute; use a path relative to the workspace"));
    }
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(s) => parts.push(s.to_string_lossy().to_string()),
            _ => return Err(format!("'{rel}' contains '..'; paths must stay inside the workspace")),
        }
    }
    if parts.is_empty() {
        return Err("empty path".into());
    }
    Ok(parts.join("/"))
}

fn safe_id(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if cleaned.is_empty() { "run".into() } else { cleaned }
}

fn ensure_git_exclude(root: &Path) {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--git-path", "info/exclude"])
        .current_dir(root)
        .output();
    let Ok(out) = out else { return };
    if !out.status.success() {
        return;
    }
    let rel = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if rel.is_empty() {
        return;
    }
    let path = if Path::new(&rel).is_absolute() { PathBuf::from(&rel) } else { root.join(&rel) };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let existing = fs::read_to_string(&path).unwrap_or_default();
    if existing.lines().any(|l| l.trim() == IGNORE_LINE) {
        return;
    }
    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(IGNORE_LINE);
    next.push('\n');
    let _ = fs::write(path, next);
}

impl CheckpointStore {
    pub fn new(root: &Path) -> Self {
        let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        Self {
            inner: Arc::new(Mutex::new(State {
                root,
                current_run: None,
                current_session: String::new(),
                current_seen: HashSet::new(),
                next_n: 0,
                history: Vec::new(),
            })),
        }
    }

    /// Start a new run so each spec has its own `<run-id>` directory.
    pub fn begin_run(&self, session_id: &str) -> String {
        let mut st = lock(&self.inner);
        let n = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
        let run_id = format!(
            "{}-{}-{n}",
            safe_id(session_id),
            session::now_secs()
        );
        st.current_run = Some(run_id.clone());
        st.current_session = session_id.to_string();
        st.current_seen.clear();
        st.next_n = 0;
        let root = st.root.clone();
        drop(st);
        ensure_git_exclude(&root);
        runlog::event(
            "run_checkpoint",
            session_id,
            json!({ "run": run_id }),
        );
        run_id
    }

    /// Snapshot a workspace-relative file once per run, before its first edit.
    pub fn snapshot(&self, rel: &str) -> Result<CheckpointEntry, String> {
        let rel = normalize_rel(rel)?;
        let (root, run_id, session_id) = {
            let st = lock(&self.inner);
            let run_id = st.current_run.clone().ok_or_else(|| "no active run for checkpoint".to_string())?;
            if let Some(existing) = st.history.iter().rev().find(|e| e.run_id == run_id && e.path == rel) {
                return Ok(existing.clone());
            }
            (st.root.clone(), run_id, st.current_session.clone())
        };
        let sandbox = Sandbox::new(root.to_str().unwrap_or(".")).map_err(|e| e.to_string())?;
        let src = sandbox.resolve(&rel)?;
        let existed = src.is_file();
        if !existed && src.exists() {
            return Err(format!("cannot checkpoint '{rel}': it is not a regular file"));
        }

        let (n, entry) = {
            let mut st = lock(&self.inner);
            if st.current_run.as_deref() != Some(run_id.as_str()) {
                return Err("run changed while creating checkpoint".into());
            }
            // Another call may have snapshotted this file while we copied it.
            if let Some(existing) = st.history.iter().rev().find(|e| e.run_id == run_id && e.path == rel) {
                return Ok(existing.clone());
            }
            let n = st.next_n + 1;
            let backup_rel = format!(".norbs-parrot/checkpoints/{run_id}/{n}/{rel}");
            if existed {
                let dest = root.join(&backup_rel);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("cannot create checkpoint folder: {e}"))?;
                }
                fs::copy(&src, &dest).map_err(|e| format!("cannot snapshot '{rel}': {e}"))?;
            }
            st.next_n = n;
            let entry = CheckpointEntry {
                run_id: run_id.clone(),
                n,
                path: rel.clone(),
                existed,
                backup: if existed { Some(backup_rel) } else { None },
                ts: session::now_secs(),
            };
            st.history.push(entry.clone());
            let run_entries: Vec<CheckpointEntry> =
                st.history.iter().filter(|e| e.run_id == run_id).cloned().collect();
            let run_dir = root.join(".norbs-parrot/checkpoints").join(&run_id);
            let _ = fs::create_dir_all(&run_dir);
            let _ = fs::write(run_dir.join("index.json"), serde_json::to_vec_pretty(&run_entries).unwrap_or_default());
            (n, entry)
        };

        runlog::event(
            "checkpoint",
            &session_id,
            json!({
                "run": run_id,
                "n": n,
                "path": entry.path,
                "existed": entry.existed,
                "backup": entry.backup,
            }),
        );
        Ok(entry)
    }

    pub fn entries(&self) -> Vec<CheckpointEntry> {
        lock(&self.inner).history.clone()
    }

    pub fn seed(&self, entries: Vec<CheckpointEntry>) {
        let mut st = lock(&self.inner);
        if st.history.is_empty() {
            st.history = entries;
        }
    }

    fn restore_entry(root: &Path, entry: &CheckpointEntry) -> Result<(), String> {
        let sandbox = Sandbox::new(root.to_str().unwrap_or(".")).map_err(|e| e.to_string())?;
        let target = sandbox.resolve(&entry.path)?;
        if entry.existed {
            let backup = entry
                .backup
                .as_ref()
                .ok_or_else(|| format!("checkpoint for {} has no backup path", entry.path))?;
            let backup_path = root.join(backup);
            if !backup_path.starts_with(root.join(".norbs-parrot/checkpoints")) {
                return Err(format!("checkpoint backup for {} escapes the workspace", entry.path));
            }
            let bytes = fs::read(&backup_path)
                .map_err(|e| format!("cannot read checkpoint {}: {e}", backup_path.display()))?;
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("cannot restore {}: {e}", entry.path))?;
            }
            fs::write(&target, bytes).map_err(|e| format!("cannot restore {}: {e}", entry.path))?;
        } else if target.exists() {
            fs::remove_file(&target).map_err(|e| format!("cannot remove {}: {e}", entry.path))?;
        }
        Ok(())
    }

    /// Restore every file from the most recent run that still has snapshots.
    /// Returns the restored paths and removes those snapshots from the undo stack.
    pub fn restore_last(&self) -> Result<Vec<String>, String> {
        let (root, entries, session_id) = {
            let st = lock(&self.inner);
            let Some(last_run) = st.history.last().map(|e| e.run_id.clone()) else {
                return Err("nothing to undo".into());
            };
            let take: Vec<CheckpointEntry> = st.history.iter().filter(|e| e.run_id == last_run).cloned().collect();
            let root = st.root.clone();
            let session_id = st.current_session.clone();
            // Remove only after each restore succeeds? Restore outside the lock is
            // simpler; keep a copy and prune entries that succeeded below.
            (root, take, session_id)
        };
        let mut restored = Vec::new();
        let mut failed = Vec::new();
        for entry in &entries {
            match Self::restore_entry(&root, entry) {
                Ok(()) => restored.push(entry.path.clone()),
                Err(e) => failed.push(e),
            }
        }
        if !restored.is_empty() {
            let restored_set: HashSet<(String, usize)> =
                entries.iter().filter(|e| restored.contains(&e.path)).map(|e| (e.run_id.clone(), e.n)).collect();
            let mut st = lock(&self.inner);
            st.history.retain(|e| !restored_set.contains(&(e.run_id.clone(), e.n)));
        }
        if !restored.is_empty() {
            runlog::event("undo", &session_id, json!({ "paths": restored }));
        }
        if failed.is_empty() {
            Ok(restored)
        } else {
            Err(failed.join("; "))
        }
    }

    /// Restore the most recent snapshot of one path.
    pub fn restore_path(&self, path: &str) -> Result<String, String> {
        let path = normalize_rel(path)?;
        let (root, entry, index, session_id) = {
            let st = lock(&self.inner);
            let idx = st
                .history
                .iter()
                .rposition(|e| e.path == path)
                .ok_or_else(|| format!("no checkpoint for {path}"))?;
            (st.root.clone(), st.history[idx].clone(), idx, st.current_session.clone())
        };
        Self::restore_entry(&root, &entry)?;
        {
            let mut st = lock(&self.inner);
            if index < st.history.len() {
                st.history.remove(index);
            }
        }
        runlog::event("undo", &session_id, json!({ "paths": [entry.path] }));
        Ok(entry.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("np-ckpt-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn snapshots_once_per_file_and_restores() {
        let d = tmp("basic");
        fs::write(d.join("a.txt"), "one").unwrap();
        let store = CheckpointStore::new(&d);
        let run = store.begin_run("s1");
        let first = store.snapshot("a.txt").unwrap();
        assert!(first.existed);
        assert_eq!(first.n, 1);
        let backup = d.join(first.backup.as_ref().unwrap());
        assert_eq!(fs::read_to_string(&backup).unwrap(), "one");
        assert!(d.join(".norbs-parrot/checkpoints").join(&run).join("1").join("a.txt").is_file());

        fs::write(d.join("a.txt"), "two").unwrap();
        let again = store.snapshot("a.txt").unwrap();
        assert_eq!(again, first, "one snapshot per file per run");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "one");

        let e = store.snapshot("new.txt").unwrap();
        assert!(!e.existed);
        assert!(e.backup.is_none());
        fs::write(d.join("new.txt"), "new").unwrap();

        let restored = store.restore_last().unwrap();
        assert!(restored.contains(&"a.txt".to_string()));
        assert!(restored.contains(&"new.txt".to_string()));
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "one");
        assert!(!d.join("new.txt").exists(), "undo deletes files that did not exist");
        assert!(store.restore_last().is_err(), "undo stack is consumed");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn restore_path_and_multiple_runs() {
        let d = tmp("paths");
        fs::write(d.join("a.txt"), "v1").unwrap();
        let store = CheckpointStore::new(&d);
        let r1 = store.begin_run("s1");
        store.snapshot("a.txt").unwrap();
        fs::write(d.join("a.txt"), "v2").unwrap();
        let r2 = store.begin_run("s1");
        assert_ne!(r1, r2);
        store.snapshot("a.txt").unwrap();
        fs::write(d.join("a.txt"), "v3").unwrap();
        assert_eq!(store.restore_path("a.txt").unwrap(), "a.txt");
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "v2");
        assert_eq!(store.restore_path("a.txt").unwrap(), "a.txt");
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "v1");
        assert!(store.restore_path("a.txt").is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn checkpoints_are_ignored_by_git_status() {
        let d = tmp("gitignore");
        let _ = std::process::Command::new("git").args(["init", "-q", "-b", "main"]).current_dir(&d).status();
        let _ = std::process::Command::new("git").args(["config", "user.email", "t@example.invalid"]).current_dir(&d).status();
        let _ = std::process::Command::new("git").args(["config", "user.name", "T"]).current_dir(&d).status();
        fs::write(d.join("a.txt"), "one").unwrap();
        let _ = std::process::Command::new("git").args(["add", "-A"]).current_dir(&d).status();
        let _ = std::process::Command::new("git").args(["commit", "-q", "-m", "init"]).current_dir(&d).status();
        let store = CheckpointStore::new(&d);
        store.begin_run("s");
        store.snapshot("a.txt").unwrap();
        assert!(d.join(".norbs-parrot/checkpoints").is_dir());
        let out = std::process::Command::new("git").args(["status", "--porcelain", "-uall"]).current_dir(&d).output().unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty(), "checkpoints must not show in git status");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rejects_parent_paths_and_logs_metadata() {
        let d = tmp("safe");
        let store = CheckpointStore::new(&d);
        store.begin_run("s-safe");
        assert!(store.snapshot("../outside").is_err());
        assert!(store.snapshot("/etc/passwd").is_err());
        let _ = fs::remove_dir_all(&d);
    }
}
