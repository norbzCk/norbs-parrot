use super::{de_bool, de_opt_usize, err, head, sandbox::Sandbox};
use crate::{checkpoint::CheckpointStore, policy::{Action, Policy}};
use rig::tool::{Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::{convert::Infallible, sync::Arc};

const MAX_READ: usize = 20_000;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", "__pycache__", ".venv"];

// ======================================================================
// read_file
// ======================================================================

#[derive(Clone)]
pub struct ReadFile(pub Sandbox);

#[derive(Deserialize)]
pub struct ReadArgs {
    path: String,
    #[serde(default, deserialize_with = "de_opt_usize")]
    start_line: Option<usize>,
    #[serde(default, deserialize_with = "de_opt_usize")]
    end_line: Option<usize>,
}

impl Tool for ReadFile {
    const NAME: &'static str = "read_file";
    type Args = ReadArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Read a text file in the workspace. Optionally give start_line and end_line \
         (1-based, inclusive) to read just part of a large file."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "e.g. src/main.rs" },
                "start_line": { "type": "integer" },
                "end_line": { "type": "integer" }
            },
            "required": ["path"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let path = match self.0.resolve(&args.path) {
            Ok(p) => p,
            Err(e) => return Ok(err(e)),
        };
        let text = match tokio::fs::read_to_string(&path).await {
            Ok(t) => t,
            Err(e) => return Ok(err(format!("cannot read '{}': {e}", args.path))),
        };
        Ok(slice_lines(&text, args.start_line, args.end_line))
    }
}

/// Apply an optional 1-based inclusive line range, then cap the size.
pub fn slice_lines(text: &str, start: Option<usize>, end: Option<usize>) -> String {
    if start.is_none() && end.is_none() {
        return head(text, MAX_READ);
    }
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let s = start.unwrap_or(1).max(1);
    let e = end.unwrap_or(total).min(total);
    if s > total || s > e {
        return err(format!("line range {s}-{e} is outside the file ({total} lines)"));
    }
    let body = lines[s - 1..e].join("\n");
    format!("[lines {s}-{e} of {total}]\n{}", head(&body, MAX_READ))
}

// ======================================================================
// write_file
// ======================================================================

#[derive(Clone)]
pub struct WriteFile {
    pub sandbox: Sandbox,
    pub policy: Arc<Policy>,
    pub checkpoints: CheckpointStore,
}

#[derive(Deserialize)]
pub struct WriteArgs {
    path: String,
    content: String,
}

impl Tool for WriteFile {
    const NAME: &'static str = "write_file";
    type Args = WriteArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Create a NEW file, or fully replace a file, with the given content. \
         To change part of an existing file use edit_file instead."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "e.g. tests/test_api.py" },
                "content": { "type": "string", "description": "the complete file content" }
            },
            "required": ["path", "content"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let path = match self.sandbox.resolve(&args.path) {
            Ok(p) => p,
            Err(e) => return Ok(err(e)),
        };
        let existing = tokio::fs::metadata(&path).await.ok().filter(|m| m.is_file()).map(|m| m.len());
        if path.is_dir() {
            return Ok(err(format!("'{}' is a directory", args.path)));
        }
        let old_text = if existing.is_some() {
            tokio::fs::read_to_string(&path).await.ok()
        } else {
            None
        };

        let title = match existing {
            Some(old) => format!("Overwrite {} ({} -> {} bytes)", args.path, old, args.content.len()),
            None => format!("Create {} ({} bytes)", args.path, args.content.len()),
        };
        let detail = match &old_text {
            Some(old) => diff_preview_file(&args.path, old, &args.content),
            None => write_preview(&args.content),
        };
        if let Err(msg) = self.policy.authorize(Action::Edit { title, detail }).await {
            return Ok(err(msg));
        }
        if let Err(e) = self.checkpoints.snapshot(&args.path) {
            return Ok(err(format!("cannot create checkpoint: {e}")));
        }

        if let Some(parent) = path.parent() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                return Ok(err(format!("cannot create folder: {e}")));
            }
        }
        Ok(match tokio::fs::write(&path, &args.content).await {
            Ok(()) => format!(
                "{} {} ({} bytes)",
                if existing.is_some() { "overwrote" } else { "created" },
                args.path,
                args.content.len()
            ),
            Err(e) => err(format!("cannot write '{}': {e}", args.path)),
        })
    }
}

// ======================================================================
// edit_file
// ======================================================================

#[derive(Clone)]
pub struct EditFile {
    pub sandbox: Sandbox,
    pub policy: Arc<Policy>,
    pub checkpoints: CheckpointStore,
}

#[derive(Deserialize)]
pub struct EditArgs {
    path: String,
    old_text: String,
    new_text: String,
    #[serde(default, deserialize_with = "de_bool")]
    replace_all: bool,
}

/// What a successful edit did.
#[derive(Debug, PartialEq)]
pub struct EditOutcome {
    pub updated: String,
    pub replaced: usize,
    /// 1-based line of the first replacement.
    pub first_line: usize,
}

/// Find the line in `original` most similar to the first non-empty line of `old`.
fn closest_line(original: &str, old: &str) -> Option<(usize, String, f64)> {
    let target = old.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut best: Option<(usize, String, f64)> = None;
    for (i, line) in original.lines().enumerate() {
        let candidate = line.trim();
        if candidate.is_empty() {
            continue;
        }
        let score = strsim::normalized_levenshtein(candidate, target);
        if score >= 0.5 && best.as_ref().is_none_or(|(_, _, b)| score > *b) {
            best = Some((i + 1, candidate.to_string(), score));
        }
    }
    best
}

/// Replace `old` with `new` in `original`. Pure function so it can be tested
/// without touching the disk. Errors are messages written for the model.
pub fn apply_edit(original: &str, old: &str, new: &str, replace_all: bool) -> Result<EditOutcome, String> {
    if old.is_empty() {
        return Err("old_text is empty. To create or fully replace a file use write_file.".into());
    }
    if old == new {
        return Err("old_text and new_text are identical; nothing to change.".into());
    }

    // Files with Windows line endings: the model usually sends "\n".
    let crlf = original.contains("\r\n") && !old.contains("\r\n");
    let (old, new) = if crlf {
        (old.replace('\n', "\r\n"), new.replace('\n', "\r\n"))
    } else {
        (old.to_string(), new.to_string())
    };

    let count = original.matches(old.as_str()).count();
    if count == 0 {
        let mut msg = String::from(
            "old_text was not found. Use read_file to see the exact current text, then copy it \
             exactly, including indentation.",
        );
        if original.contains(old.trim()) {
            msg.push_str(" (A match exists if leading/trailing whitespace is ignored, so check indentation.)");
        }
        if let Some((line_no, line, score)) = closest_line(original, &old) {
            let shown: String = line.chars().take(120).collect();
            msg.push_str(&format!(
                " Closest line is line {line_no}: `{shown}` ({:.0}% similar).",
                score * 100.0
            ));
        }
        return Err(msg);
    }
    if count > 1 && !replace_all {
        return Err(format!(
            "old_text appears {count} times. Include more surrounding lines so it matches exactly \
             once, or set replace_all to true to change every occurrence."
        ));
    }

    let first_idx = original.find(old.as_str()).unwrap_or(0);
    let first_line = original[..first_idx].matches('\n').count() + 1;
    let (updated, replaced) = if replace_all {
        (original.replace(old.as_str(), &new), count)
    } else {
        (original.replacen(old.as_str(), &new, 1), 1)
    };
    Ok(EditOutcome { updated, replaced, first_line })
}

/// Line-level diff operations: ' ' equal, '-' removed, '+' added.
fn diff_ops(old: &str, new: &str) -> Vec<(char, String)> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let (n, m) = (a.len(), b.len());
    // Cap the LCS table; giant rewrites fall back to a single removed/added block.
    if n.saturating_mul(m) > 1_000_000 {
        let mut pre = 0;
        while pre < n && pre < m && a[pre] == b[pre] {
            pre += 1;
        }
        let mut suf = 0;
        while suf < n - pre && suf < m - pre && a[n - 1 - suf] == b[m - 1 - suf] {
            suf += 1;
        }
        let mut ops: Vec<(char, String)> = Vec::new();
        for line in &a[..pre] {
            ops.push((' ', (*line).to_string()));
        }
        for line in &a[pre..n - suf] {
            ops.push(('-', (*line).to_string()));
        }
        for line in &b[pre..m - suf] {
            ops.push(('+', (*line).to_string()));
        }
        for line in &a[n - suf..] {
            ops.push((' ', (*line).to_string()));
        }
        return ops;
    }
    let w = m + 1;
    let mut dp = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * w + j] = if a[i] == b[j] {
                dp[(i + 1) * w + j + 1] + 1
            } else {
                dp[(i + 1) * w + j].max(dp[i * w + j + 1])
            };
        }
    }
    let mut ops = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push((' ', a[i].to_string()));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * w + j] >= dp[i * w + j + 1] {
            ops.push(('-', a[i].to_string()));
            i += 1;
        } else {
            ops.push(('+', b[j].to_string()));
            j += 1;
        }
    }
    while i < n {
        ops.push(('-', a[i].to_string()));
        i += 1;
    }
    while j < m {
        ops.push(('+', b[j].to_string()));
        j += 1;
    }
    ops
}

/// Unified diff with 3 lines of context. `max_lines` caps the emitted lines
/// and appends a marker with how many were omitted.
pub fn unified_diff(old_label: &str, new_label: &str, old: &str, new: &str, max_lines: usize) -> String {
    const CONTEXT: usize = 3;
    let ops = diff_ops(old, new);
    if ops.iter().all(|(c, _)| *c == ' ') {
        return "(no changes)".into();
    }
    let len = ops.len();
    let mut old_at = vec![1usize; len + 1];
    let mut new_at = vec![1usize; len + 1];
    let (mut o, mut n) = (1usize, 1usize);
    for (i, (c, _)) in ops.iter().enumerate() {
        old_at[i] = o;
        new_at[i] = n;
        match c {
            ' ' => {
                o += 1;
                n += 1;
            }
            '-' => o += 1,
            '+' => n += 1,
            _ => {}
        }
    }
    old_at[len] = o;
    new_at[len] = n;

    let changes: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(i, (c, _))| if *c != ' ' { Some(i) } else { None })
        .collect();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in changes {
        let s = idx.saturating_sub(CONTEXT);
        let e = (idx + CONTEXT + 1).min(len);
        if let Some(last) = ranges.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        ranges.push((s, e));
    }

    let mut lines: Vec<String> = vec![format!("--- {old_label}"), format!("+++ {new_label}")];
    for (s, e) in ranges {
        let old_count = ops[s..e].iter().filter(|(c, _)| *c != '+').count();
        let new_count = ops[s..e].iter().filter(|(c, _)| *c != '-').count();
        let old_start = if old_count == 0 { old_at[s].saturating_sub(1) } else { old_at[s] };
        let new_start = if new_count == 0 { new_at[s].saturating_sub(1) } else { new_at[s] };
        lines.push(format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@"));
        for (c, text) in &ops[s..e] {
            lines.push(format!("{c}{text}"));
        }
    }
    if lines.len() > max_lines {
        let omitted = lines.len() - max_lines;
        lines.truncate(max_lines);
        lines.push(format!("… {omitted} more diff lines"));
    }
    lines.join("\n")
}

/// Unified diff for a whole file (used when editing or overwriting).
pub fn diff_preview_file(path: &str, original: &str, updated: &str) -> String {
    unified_diff(&format!("a/{path}"), &format!("b/{path}"), original, updated, 80)
}

/// Diff preview of a replacement snippet.
#[allow(dead_code)]
pub fn diff_preview(old: &str, new: &str) -> String {
    unified_diff("before", "after", old, new, 40)
}

/// Head/tail preview for a new file (or an overwrite whose old text is unreadable).
pub fn write_preview(content: &str) -> String {
    const HEAD: usize = 12;
    const TAIL: usize = 6;
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return "+ (empty file)".into();
    }
    let mut out: Vec<String> = Vec::new();
    if lines.len() <= HEAD + TAIL {
        for line in &lines {
            out.push(format!("+ {line}"));
        }
    } else {
        for line in &lines[..HEAD] {
            out.push(format!("+ {line}"));
        }
        out.push(format!("  … {} lines omitted …", lines.len() - HEAD - TAIL));
        for line in &lines[lines.len() - TAIL..] {
            out.push(format!("+ {line}"));
        }
    }
    out.join("\n")
}

impl Tool for EditFile {
    const NAME: &'static str = "edit_file";
    type Args = EditArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Edit an existing file by replacing exact text. old_text must match the file exactly \
         (including indentation) and appear once, unless replace_all is true. \
         Read the file first. Prefer this over write_file for existing files."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "old_text": { "type": "string", "description": "exact text to replace" },
                "new_text": { "type": "string", "description": "replacement text" },
                "replace_all": { "type": "boolean", "description": "replace every occurrence (default false)" }
            },
            "required": ["path", "old_text", "new_text"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let path = match self.sandbox.resolve(&args.path) {
            Ok(p) => p,
            Err(e) => return Ok(err(e)),
        };
        let original = match tokio::fs::read_to_string(&path).await {
            Ok(t) => t,
            Err(e) => return Ok(err(format!("cannot read '{}': {e}", args.path))),
        };
        let outcome = match apply_edit(&original, &args.old_text, &args.new_text, args.replace_all) {
            Ok(o) => o,
            Err(msg) => return Ok(err(msg)),
        };

        let title = format!(
            "Edit {} (line {}, {} occurrence{})",
            args.path,
            outcome.first_line,
            outcome.replaced,
            if outcome.replaced == 1 { "" } else { "s" }
        );
        let detail = diff_preview_file(&args.path, &original, &outcome.updated);
        if let Err(msg) = self.policy.authorize(Action::Edit { title, detail }).await {
            return Ok(err(msg));
        }
        if let Err(e) = self.checkpoints.snapshot(&args.path) {
            return Ok(err(format!("cannot create checkpoint: {e}")));
        }

        Ok(match tokio::fs::write(&path, &outcome.updated).await {
            Ok(()) => format!(
                "edited {}: replaced {} occurrence{} (first at line {})",
                args.path,
                outcome.replaced,
                if outcome.replaced == 1 { "" } else { "s" },
                outcome.first_line
            ),
            Err(e) => err(format!("cannot write '{}': {e}", args.path)),
        })
    }
}

// ======================================================================
// list_dir
// ======================================================================

#[derive(Clone)]
pub struct ListDir(pub Sandbox);

#[derive(Deserialize)]
pub struct ListArgs {
    #[serde(default)]
    path: Option<String>,
}

impl Tool for ListDir {
    const NAME: &'static str = "list_dir";
    type Args = ListArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "List the files and folders in a workspace directory (not recursive). \
         Omit path for the workspace root. Folders end with '/'."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": { "path": { "type": "string", "description": "folder, default is the root" } }
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let rel = args.path.unwrap_or_else(|| ".".into());
        let dir = match self.0.resolve(&rel) {
            Ok(p) => p,
            Err(e) => return Ok(err(e)),
        };
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) => return Ok(err(format!("cannot list '{rel}': {e}"))),
        };
        let mut names = Vec::new();
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            if SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
            names.push(if is_dir { format!("{name}/") } else { name });
        }
        names.sort();
        Ok(if names.is_empty() { "(empty)".into() } else { names.join("\n") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_replaces_a_unique_match() {
        let src = "a\nb\nc\n";
        let out = apply_edit(src, "b", "B", false).unwrap();
        assert_eq!(out.updated, "a\nB\nc\n");
        assert_eq!(out.replaced, 1);
        assert_eq!(out.first_line, 2);
    }

    #[test]
    fn edit_rejects_ambiguous_match_unless_replace_all() {
        let src = "x\nx\n";
        assert!(apply_edit(src, "x", "y", false).unwrap_err().contains("2 times"));
        let out = apply_edit(src, "x", "y", true).unwrap();
        assert_eq!(out.updated, "y\ny\n");
        assert_eq!(out.replaced, 2);
    }

    #[test]
    fn edit_reports_missing_text_and_whitespace_hint() {
        let src = "    return x\n";
        let e = apply_edit(src, "  return x  ", "return y", false).unwrap_err();
        assert!(e.contains("not found"));
        let e = apply_edit("abc", "zzz", "q", false).unwrap_err();
        assert!(!e.contains("whitespace"));
    }

    #[test]
    fn args_accept_strings_for_numbers_and_bools() {
        let e: EditArgs = serde_json::from_str(
            r#"{"path":"a.txt","old_text":"x","new_text":"y","replace_all":"true"}"#,
        )
        .unwrap();
        assert!(e.replace_all);
        let r: ReadArgs =
            serde_json::from_str(r#"{"path":"a.txt","start_line":"2","end_line":4}"#).unwrap();
        assert_eq!(r.start_line, Some(2));
        assert_eq!(r.end_line, Some(4));
    }

    #[test]
    fn edit_not_found_names_the_closest_line() {
        let src = "def f():\n    return x + 1\n";
        let e = apply_edit(src, "    return x + 2", "    return x + 3", false).unwrap_err();
        assert!(e.contains("line 2"), "got: {e}");
        assert!(e.contains("return x + 1"), "got: {e}");
        assert!(e.contains("similar"), "got: {e}");
    }

    #[test]
    fn edit_rejects_empty_and_identical() {
        assert!(apply_edit("abc", "", "x", false).is_err());
        assert!(apply_edit("abc", "a", "a", false).is_err());
    }

    #[test]
    fn edit_handles_crlf_files() {
        let src = "one\r\ntwo\r\nthree\r\n";
        let out = apply_edit(src, "one\ntwo", "1\n2", false).unwrap();
        assert_eq!(out.updated, "1\r\n2\r\nthree\r\n");
    }

    #[test]
    fn slice_lines_ranges() {
        let t = "1\n2\n3\n4\n";
        assert_eq!(slice_lines(t, Some(2), Some(3)), "[lines 2-3 of 4]\n2\n3");
        assert!(slice_lines(t, Some(9), None).starts_with("ERROR"));
        assert_eq!(slice_lines(t, None, None), t);
    }

    #[test]
    fn diff_preview_is_unified_with_context_and_line_numbers() {
        let src = "one\ntwo\nthree\nfour\nfive\n";
        let out = apply_edit(src, "three", "THREE", false).unwrap();
        let d = diff_preview_file("f.txt", src, &out.updated);
        assert!(d.contains("--- a/f.txt"), "got: {d}");
        assert!(d.contains("+++ b/f.txt"), "got: {d}");
        assert!(d.contains("@@ -1,5 +1,5 @@"), "got: {d}");
        assert!(d.contains(" two\n-three\n+THREE\n four"), "got: {d}");
        let small = diff_preview("a\nb", "c");
        assert!(small.contains("-a\n-b\n+c"), "got: {small}");
        assert!(!small.contains("+ c"), "old block style must be gone");
    }

    #[test]
    fn unified_diff_marks_truncated_lines() {
        let old = (0..100).map(|i| format!("old{i}")).collect::<Vec<_>>().join("\n");
        let new = (0..100).map(|i| format!("new{i}")).collect::<Vec<_>>().join("\n");
        let d = unified_diff("a", "b", &old, &new, 10);
        assert_eq!(d.lines().count(), 11);
        assert!(d.lines().last().unwrap().contains("more diff lines"));
    }

    #[test]
    fn write_preview_shows_head_and_tail() {
        let content = (1..=40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let d = write_preview(&content);
        assert!(d.contains("+ line 1"), "got: {d}");
        assert!(d.contains("+ line 40"), "got: {d}");
        assert!(!d.contains("+ line 20"), "middle should be omitted: {d}");
        assert!(d.contains("lines omitted"));
        assert_eq!(write_preview(""), "+ (empty file)");
    }
}
