//! Append-only JSONL log of agent runs (one JSON object per line) in
//! `<data dir>/runs.jsonl`. It records what was asked, every tool call and
//! result, and how each run ended, so runs can be replayed, debugged and scored.
//! Logging is best-effort: a failure here never interrupts the agent.

use crate::session;
use serde_json::{json, Value};
use std::{fs, io::Write, sync::Mutex};

const MAX_BYTES: u64 = 5 * 1024 * 1024;
static LOCK: Mutex<()> = Mutex::new(());

/// Cut a string for the log (keeps lines small and avoids logging huge outputs).
pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[+{} bytes]", &s[..end], s.len() - end)
}

/// Write one event. `fields` must be a JSON object; `kind` and `ts` are added.
pub fn event(kind: &str, session_id: &str, fields: Value) {
    let mut obj = json!({ "v": 1, "ts": session::now_secs(), "kind": kind, "session": session_id });
    if let (Some(base), Some(extra)) = (obj.as_object_mut(), fields.as_object()) {
        for (k, v) in extra {
            base.insert(k.clone(), v.clone());
        }
    }
    let Ok(line) = serde_json::to_string(&obj) else { return };

    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = session::data_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("runs.jsonl");
    if fs::metadata(&path).map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
        let _ = fs::rename(&path, dir.join("runs.1.jsonl"));
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_marks_truncation() {
        assert_eq!(clip("abc", 10), "abc");
        assert!(clip("abcdefgh", 3).starts_with("abc…[+5 bytes]"));
    }
}
