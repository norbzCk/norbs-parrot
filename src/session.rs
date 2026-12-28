//! Saved conversations (so a chat can be resumed) and history trimming
//! (so a long chat does not overflow a small model's context window).

use anyhow::{Context, Result};
use rig::completion::Message;
use rig::message::UserContent;
use crate::{checkpoint::CheckpointEntry, redact, tools::todo::TodoItem};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const FORMAT_VERSION: u32 = 1;

/// `$XDG_DATA_HOME/norbs-parrot`, else `~/.local/share/norbs-parrot`.
pub fn data_dir() -> PathBuf {
    if let Some(x) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(x).join("norbs-parrot");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/share/norbs-parrot")
}

fn sessions_dir() -> PathBuf {
    data_dir().join("sessions")
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn new_session_id() -> String {
    format!("{}-{}", now_secs(), std::process::id())
}

#[derive(Serialize, Deserialize)]
struct SessionFile {
    version: u32,
    workspace: String,
    model: String,
    updated: u64,
    messages: Vec<Message>,
    #[serde(default)]
    todos: Vec<TodoItem>,
    #[serde(default)]
    checkpoints: Vec<CheckpointEntry>,
}

/// Just enough to find the newest session for a workspace without parsing every message.
#[derive(Deserialize)]
struct SessionHeader {
    #[serde(default)]
    version: u32,
    workspace: String,
    updated: u64,
}

pub struct Loaded {
    pub id: String,
    pub messages: Vec<Message>,
    pub todos: Vec<TodoItem>,
    pub checkpoints: Vec<CheckpointEntry>,
}

pub fn save(
    id: &str,
    workspace: &str,
    model: &str,
    messages: &[Message],
    todos: &[TodoItem],
    checkpoints: &[CheckpointEntry],
) -> Result<()> {
    save_in(&sessions_dir(), id, workspace, model, messages, todos, checkpoints)
}

pub fn load_latest(workspace: &str) -> Result<Option<Loaded>> {
    load_latest_in(&sessions_dir(), workspace)
}

fn save_in(
    dir: &Path,
    id: &str,
    workspace: &str,
    model: &str,
    messages: &[Message],
    todos: &[TodoItem],
    checkpoints: &[CheckpointEntry],
) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let file = SessionFile {
        version: FORMAT_VERSION,
        workspace: workspace.to_string(),
        model: model.to_string(),
        updated: now_secs(),
        messages: messages.to_vec(),
        todos: todos.to_vec(),
        checkpoints: checkpoints.to_vec(),
    };
    let mut value = serde_json::to_value(&file)?;
    redact::scrub_json(&mut value);
    let json = serde_json::to_vec(&value)?;
    // Write to a temp file and rename, so a crash never leaves a half-written session.
    let tmp = dir.join(format!("{id}.json.tmp"));
    fs::write(&tmp, json)?;
    fs::rename(&tmp, dir.join(format!("{id}.json")))?;
    Ok(())
}

fn load_latest_in(dir: &Path, workspace: &str) -> Result<Option<Loaded>> {
    let Ok(rd) = fs::read_dir(dir) else { return Ok(None) };
    let mut best: Option<(u64, PathBuf)> = None;
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        let Ok(h) = serde_json::from_slice::<SessionHeader>(&bytes) else { continue };
        if h.version != FORMAT_VERSION || h.workspace != workspace {
            continue;
        }
        if best.as_ref().is_none_or(|(t, _)| h.updated >= *t) {
            best = Some((h.updated, path));
        }
    }
    let Some((_, path)) = best else { return Ok(None) };
    let file: SessionFile = serde_json::from_slice(&fs::read(&path)?)
        .with_context(|| format!("session file {} is corrupt", path.display()))?;
    let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or("session").to_string();
    Ok(Some(Loaded { id, messages: file.messages, todos: file.todos, checkpoints: file.checkpoints }))
}

// ---------- history trimming ----------

fn size_of(m: &Message) -> usize {
    serde_json::to_string(m).map(|s| s.len()).unwrap_or(0)
}

/// A turn starts at a user message that carries text (not a tool result).
fn is_turn_start(m: &Message) -> bool {
    match m {
        Message::User { content } => !content.iter().any(|c| matches!(c, UserContent::ToolResult(_))),
        _ => false,
    }
}

/// Drop the oldest whole turns until the history fits `budget_chars`.
/// Whole turns only, so a tool call is never separated from its result.
/// Returns how many messages were dropped.
pub fn trim_history(messages: &mut Vec<Message>, budget_chars: usize) -> usize {
    let mut dropped = 0;
    loop {
        let total: usize = messages.iter().map(size_of).sum();
        if total <= budget_chars {
            return dropped;
        }
        let starts: Vec<usize> =
            messages.iter().enumerate().filter(|(_, m)| is_turn_start(m)).map(|(i, _)| i).collect();
        let Some(&cut) = starts.get(1) else { return dropped };
        messages.drain(..cut);
        dropped += cut;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("np-sess-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn convo(turns: usize, pad: usize) -> Vec<Message> {
        let mut v = Vec::new();
        for i in 0..turns {
            v.push(Message::user(format!("question {i} {}", "x".repeat(pad))));
            v.push(Message::assistant(format!("answer {i}")));
        }
        v
    }

    #[test]
    fn save_and_resume_roundtrip() {
        let dir = tmp("roundtrip");
        let msgs = convo(2, 0);
        save_in(&dir, "s1", "/work/a", "m", &msgs, &[], &[]).unwrap();
        let loaded = load_latest_in(&dir, "/work/a").unwrap().unwrap();
        assert_eq!(loaded.id, "s1");
        assert_eq!(loaded.messages, msgs);
    }

    #[test]
    fn resume_only_matches_same_workspace() {
        let dir = tmp("workspace");
        save_in(&dir, "s1", "/work/a", "m", &convo(1, 0), &[], &[]).unwrap();
        assert!(load_latest_in(&dir, "/work/b").unwrap().is_none());
        assert!(load_latest_in(&tmp("missing"), "/work/a").unwrap().is_none());
    }

    #[test]
    fn saves_todos_and_loads_old_sessions_without_them() {
        use crate::checkpoint::CheckpointEntry;
        use crate::tools::todo::{TodoItem, TodoStatus};
        let dir = tmp("todos");
        let todos = vec![TodoItem { content: "do it".into(), status: TodoStatus::InProgress }];
        let ckpts = vec![CheckpointEntry { run_id: "r".into(), n: 1, path: "a.txt".into(), existed: true, backup: Some(".norbs-parrot/checkpoints/r/1/a.txt".into()), ts: 1 }];
        save_in(&dir, "s1", "/work/a", "m", &convo(1, 0), &todos, &ckpts).unwrap();
        let loaded = load_latest_in(&dir, "/work/a").unwrap().unwrap();
        assert_eq!(loaded.todos, todos);
        assert_eq!(loaded.checkpoints, ckpts);

        let old_dir = tmp("old");
        fs::create_dir_all(&old_dir).unwrap();
        fs::write(
            old_dir.join("old.json"),
            r#"{"version":1,"workspace":"/work/a","model":"m","updated":1,"messages":[]}"#,
        )
        .unwrap();
        let old = load_latest_in(&old_dir, "/work/a").unwrap().unwrap();
        assert!(old.todos.is_empty());
        assert!(old.checkpoints.is_empty());
        assert!(old.messages.is_empty());
    }

    #[test]
    fn trim_drops_oldest_whole_turns() {
        let mut msgs = convo(6, 200);
        let before = msgs.len();
        let dropped = trim_history(&mut msgs, 900);
        assert!(dropped > 0 && dropped.is_multiple_of(2), "drops whole user+assistant turns");
        assert_eq!(msgs.len(), before - dropped);
        assert!(matches!(msgs[0], Message::User { .. }), "history must start on a user turn");
        let last = serde_json::to_string(msgs.last().unwrap()).unwrap();
        assert!(last.contains("answer 5"), "newest turn is kept");
    }

    #[test]
    fn trim_keeps_a_single_oversized_turn() {
        let mut msgs = convo(1, 5000);
        assert_eq!(trim_history(&mut msgs, 100), 0);
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn trim_is_a_noop_when_it_fits() {
        let mut msgs = convo(3, 0);
        assert_eq!(trim_history(&mut msgs, 100_000), 0);
    }
}
