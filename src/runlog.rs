//! Append-only JSONL log of agent runs (one JSON object per line) in
//! `<data dir>/runs.jsonl`. It records what was asked, every tool call and
//! result, and how each run ended, so runs can be replayed, debugged and scored.
//! Logging is best-effort: a failure here never interrupts the agent.

use crate::{redact, session};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};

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
    let mut fields = fields;
    redact::scrub_json(&mut fields);
    let mut obj = json!({ "v": 1, "ts": session::now_secs(), "kind": kind, "session": session_id });
    if let (Some(base), Some(extra)) = (obj.as_object_mut(), fields.as_object()) {
        for (k, v) in extra {
            base.insert(k.clone(), v.clone());
        }
    }
    let Ok(line) = serde_json::to_string(&obj) else { return };
    let line = redact::scrub_str(&line);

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


/// Path of the JSONL run log.
pub fn log_path() -> PathBuf {
    session::data_dir().join("runs.jsonl")
}

/// Parse JSONL text, silently skipping malformed lines.
pub fn parse_events(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                None
            } else {
                serde_json::from_str::<Value>(line).ok()
            }
        })
        .collect()
}

/// Read and parse a JSONL run log; missing files and bad lines are ignored.
pub fn read_events(path: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(path) else { return Vec::new() };
    parse_events(&text)
}

/// One finished (or unfinished) run shown by `norps-parrot runs`.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRow {
    pub session: String,
    pub ts: u64,
    pub status: String,
    pub mode: String,
    pub prompt: String,
    pub tool_calls: usize,
    pub secs: f32,
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

/// Pair `run_start` and `run_end` events into run summaries.
pub fn summarize(events: &[Value]) -> Vec<RunRow> {
    let mut pending: Vec<(String, Value)> = Vec::new();
    let mut rows = Vec::new();
    for ev in events {
        let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
        let session = str_field(ev, "session");
        match kind {
            "run_start" => pending.push((session, ev.clone())),
            "run_end" => {
                let pos = pending.iter().rposition(|(s, _)| s == &session);
                let start = pos.map(|i| pending.remove(i).1);
                let (ts, mode, prompt) = match start {
                    Some(st) => (
                        st.get("ts").and_then(Value::as_u64).unwrap_or(0),
                        str_field(&st, "mode"),
                        str_field(&st, "prompt"),
                    ),
                    None => (ev.get("ts").and_then(Value::as_u64).unwrap_or(0), String::new(), String::new()),
                };
                rows.push(RunRow {
                    session: session.clone(),
                    ts,
                    status: str_field(ev, "status"),
                    mode,
                    prompt,
                    tool_calls: ev.get("tool_calls").and_then(Value::as_u64).unwrap_or(0) as usize,
                    secs: ev.get("secs").and_then(Value::as_f64).unwrap_or(0.0) as f32,
                });
            }
            _ => {}
        }
    }
    for (session, start) in pending {
        rows.push(RunRow {
            session,
            ts: start.get("ts").and_then(Value::as_u64).unwrap_or(0),
            status: "incomplete".into(),
            mode: str_field(&start, "mode"),
            prompt: str_field(&start, "prompt"),
            tool_calls: 0,
            secs: 0.0,
        });
    }
    rows
}

/// Format a Unix timestamp as UTC `YYYY-MM-DD HH:MM:SS`.
pub fn format_time(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{d:02} {h:02}:{m:02}:{s:02}")
}

/// Events belonging to one session, in log order.
pub fn events_for_session(events: &[Value], session: &str) -> Vec<Value> {
    events
        .iter()
        .filter(|ev| str_field(ev, "session") == session)
        .cloned()
        .collect()
}

/// One human-readable line for `runs show`.
pub fn show_event(ev: &Value) -> Option<String> {
    let kind = ev.get("kind").and_then(Value::as_str)?;
    let ts = ev.get("ts").and_then(Value::as_u64).unwrap_or(0);
    let time = format_time(ts);
    let line = match kind {
        "run_start" => format!(
            "{time}  START   mode={} workspace={} prompt=\"{}\"",
            str_field(ev, "mode"),
            str_field(ev, "workspace"),
            clip(&str_field(ev, "prompt"), 100)
        ),
        "tool_call" => format!(
            "{time}  TOOL    {} {}",
            str_field(ev, "name"),
            clip(&str_field(ev, "args"), 140)
        ),
        "tool_result" => format!(
            "{time}  RESULT  {} ok={} {}",
            str_field(ev, "name"),
            ev.get("ok").and_then(Value::as_bool).unwrap_or(false),
            clip(&str_field(ev, "text"), 140)
        ),
        "nudge" => format!("{time}  NUDGE   {}", str_field(ev, "reason")),
        "checkpoint" => format!(
            "{time}  CKPT    run={} #{} path={} existed={} backup={}",
            str_field(ev, "run"),
            ev.get("n").and_then(Value::as_u64).unwrap_or(0),
            str_field(ev, "path"),
            ev.get("existed").and_then(Value::as_bool).unwrap_or(false),
            str_field(ev, "backup")
        ),
        "undo" => format!(
            "{time}  UNDO    {}",
            ev.get("paths").map(Value::to_string).unwrap_or_else(|| "[]".into())
        ),
        "run_end" => format!(
            "{time}  END     status={} secs={:.1} tools={} tokens={}/{} answer=\"{}\"",
            str_field(ev, "status"),
            ev.get("secs").and_then(Value::as_f64).unwrap_or(0.0),
            ev.get("tool_calls").and_then(Value::as_u64).unwrap_or(0),
            ev.get("tokens_in").and_then(Value::as_u64).unwrap_or(0),
            ev.get("tokens_out").and_then(Value::as_u64).unwrap_or(0),
            clip(&str_field(ev, "answer"), 100)
        ),
        other => format!("{time}  {other}  {}", clip(&ev.to_string(), 160)),
    };
    Some(redact::scrub_str(&line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_marks_truncation() {
        assert_eq!(clip("abc", 10), "abc");
        assert!(clip("abcdefgh", 3).starts_with("abc…[+5 bytes]"));
    }

    #[test]
    fn parses_log_and_tolerates_malformed_lines() {
        let text = "{\"kind\":\"run_start\",\"session\":\"s1\",\"ts\":0,\"mode\":\"ask\",\"prompt\":\"hi\"}\nnot json\n\n{\"kind\":\"tool_call\",\"session\":\"s1\",\"name\":\"read_file\",\"args\":\"{}\"}\n{\"kind\":\"run_end\",\"session\":\"s1\",\"ts\":2,\"status\":\"ok\",\"tool_calls\":1,\"secs\":1.5}\n";
        let events = parse_events(text);
        assert_eq!(events.len(), 3);
        let rows = summarize(&events);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "ok");
        assert_eq!(rows[0].mode, "ask");
        assert_eq!(rows[0].prompt, "hi");
        assert_eq!(rows[0].tool_calls, 1);
        assert!((rows[0].secs - 1.5).abs() < 0.01);
    }

    #[test]
    fn pairs_multiple_runs_in_the_same_session() {
        let events = parse_events(
            "{\"kind\":\"run_start\",\"session\":\"s\",\"ts\":1,\"mode\":\"ask\",\"prompt\":\"a\"}\n\
             {\"kind\":\"run_end\",\"session\":\"s\",\"ts\":2,\"status\":\"ok\",\"tool_calls\":0,\"secs\":1}\n\
             {\"kind\":\"run_start\",\"session\":\"s\",\"ts\":3,\"mode\":\"ask\",\"prompt\":\"b\"}\n\
             {\"kind\":\"run_end\",\"session\":\"s\",\"ts\":4,\"status\":\"error\",\"tool_calls\":2,\"secs\":2}\n",
        );
        let rows = summarize(&events);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].prompt, "a");
        assert_eq!(rows[1].prompt, "b");
        assert_eq!(rows[1].status, "error");
    }

    #[test]
    fn formats_timestamps_and_filters_session() {
        assert_eq!(format_time(0), "1970-01-01 00:00:00");
        assert_eq!(format_time(1_700_000_000), "2023-11-14 22:13:20");
        let events = parse_events(
            "{\"kind\":\"run_start\",\"session\":\"a\",\"ts\":0}\n{\"kind\":\"run_start\",\"session\":\"b\",\"ts\":1}\n",
        );
        assert_eq!(events_for_session(&events, "a").len(), 1);
        assert!(show_event(&events[0]).unwrap().contains("START"));
    }
}
