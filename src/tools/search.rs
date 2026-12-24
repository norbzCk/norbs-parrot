//! `grep` and `glob`: find code without reading whole files. Both respect
//! .gitignore, skip build/vendor folders and binary files, never follow
//! symlinks, and cap their output so they cannot flood a small model's context.

use super::{clip_line, de_bool, de_opt_usize, err, head, sandbox::Sandbox};
use globset::{Glob, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use rig::tool::{Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::{
    convert::Infallible,
    path::{Path, PathBuf},
};

const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", "__pycache__", ".venv"];
const MAX_FILE_BYTES: u64 = 1_000_000;
const MAX_OUTPUT_BYTES: usize = 12_000;
const DEFAULT_GREP_RESULTS: usize = 100;
const MAX_GREP_RESULTS: usize = 500;
const MAX_GLOB_RESULTS: usize = 200;

fn walker(base: &Path) -> ignore::Walk {
    WalkBuilder::new(base)
        .hidden(false) // include dotfiles like .github/; .git itself is skipped below
        .git_global(false)
        .require_git(false) // honor .gitignore even when the folder is not a repo
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(|e| {
            e.depth() == 0 || !SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref())
        })
        .build()
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy().to_string()
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, String> {
    Glob::new(pattern)
        .map(|g| g.compile_matcher())
        .map_err(|e| format!("invalid glob '{pattern}': {e}"))
}

// ======================================================================
// grep
// ======================================================================

#[derive(Debug, PartialEq)]
pub struct GrepOutcome {
    pub lines: Vec<String>,
    pub truncated: bool,
}

/// Search every text file under `base` for `pattern`. Pure and synchronous so it
/// is easy to test; the tool runs it on a blocking thread.
pub fn grep_dir(
    root: &Path,
    base: &Path,
    pattern: &str,
    ignore_case: bool,
    file_glob: Option<&str>,
    max_results: usize,
) -> Result<GrepOutcome, String> {
    let re = RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .size_limit(1 << 20)
        .build()
        .map_err(|e| format!("invalid regex: {e}"))?;
    let glob = file_glob.map(compile_glob).transpose()?;

    let mut lines = Vec::new();
    let mut truncated = false;
    'files: for entry in walker(base).flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        let rel_path = rel(root, path);
        if let Some(g) = &glob {
            if !g.is_match(&rel_path) {
                continue;
            }
        }
        if entry.metadata().map(|m| m.len() > MAX_FILE_BYTES).unwrap_or(true) {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else { continue };
        if bytes.contains(&0) {
            continue; // binary
        }
        let text = String::from_utf8_lossy(&bytes);
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                lines.push(format!("{rel_path}:{}: {}", i + 1, clip_line(line, 200)));
                if lines.len() >= max_results {
                    truncated = true;
                    break 'files;
                }
            }
        }
    }
    Ok(GrepOutcome { lines, truncated })
}

#[derive(Clone)]
pub struct Grep(pub Sandbox);

#[derive(Deserialize)]
pub struct GrepArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default, deserialize_with = "de_bool")]
    ignore_case: bool,
    #[serde(default, deserialize_with = "de_opt_usize")]
    max_results: Option<usize>,
}

impl Tool for Grep {
    const NAME: &'static str = "grep";
    type Args = GrepArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Search file contents with a regular expression. Returns path:line: text. \
         Use it to find where something is defined or used before reading files."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "regex, e.g. def clamp|TODO" },
                "path": { "type": "string", "description": "folder to search (default: whole workspace)" },
                "glob": { "type": "string", "description": "only these files, e.g. *.py or src/**/*.rs" },
                "ignore_case": { "type": "boolean" },
                "max_results": { "type": "integer", "description": "default 100" }
            },
            "required": ["pattern"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let base = match self.0.resolve(args.path.as_deref().unwrap_or(".")) {
            Ok(p) => p,
            Err(e) => return Ok(err(e)),
        };
        let root = self.0.root().to_path_buf();
        let max = args.max_results.unwrap_or(DEFAULT_GREP_RESULTS).clamp(1, MAX_GREP_RESULTS);

        let result = tokio::task::spawn_blocking(move || {
            grep_dir(&root, &base, &args.pattern, args.ignore_case, args.glob.as_deref(), max)
        })
        .await;

        Ok(match result {
            Err(e) => err(format!("search failed: {e}")),
            Ok(Err(msg)) => err(msg),
            Ok(Ok(out)) if out.lines.is_empty() => "no matches".into(),
            Ok(Ok(out)) => {
                let mut text = head(&out.lines.join("\n"), MAX_OUTPUT_BYTES);
                if out.truncated {
                    text.push_str(&format!(
                        "\n[stopped at {} results; narrow the pattern, path or glob]",
                        out.lines.len()
                    ));
                }
                text
            }
        })
    }
}

// ======================================================================
// glob
// ======================================================================

/// List files under `base` whose workspace-relative path matches `pattern`.
pub fn glob_dir(root: &Path, base: &Path, pattern: &str) -> Result<(Vec<String>, bool), String> {
    let matcher = compile_glob(pattern)?;
    let mut found = Vec::new();
    let mut truncated = false;
    for entry in walker(base).flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel_path = rel(root, entry.path());
        if matcher.is_match(&rel_path) {
            if found.len() >= MAX_GLOB_RESULTS {
                truncated = true;
                break;
            }
            found.push(rel_path);
        }
    }
    Ok((found, truncated))
}

#[derive(Clone)]
pub struct GlobFiles(pub Sandbox);

#[derive(Deserialize)]
pub struct GlobArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
}

impl Tool for GlobFiles {
    const NAME: &'static str = "glob";
    type Args = GlobArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Find files by name pattern, e.g. **/*.py, src/**/*.rs or Cargo.toml. \
         Returns workspace-relative paths."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "e.g. **/test_*.py" },
                "path": { "type": "string", "description": "folder to search (default: whole workspace)" }
            },
            "required": ["pattern"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let base: PathBuf = match self.0.resolve(args.path.as_deref().unwrap_or(".")) {
            Ok(p) => p,
            Err(e) => return Ok(err(e)),
        };
        let root = self.0.root().to_path_buf();
        let result =
            tokio::task::spawn_blocking(move || glob_dir(&root, &base, &args.pattern)).await;

        Ok(match result {
            Err(e) => err(format!("search failed: {e}")),
            Ok(Err(msg)) => err(msg),
            Ok(Ok((files, _))) if files.is_empty() => "no files matched".into(),
            Ok(Ok((files, truncated))) => {
                let mut text = files.join("\n");
                if truncated {
                    text.push_str(&format!("\n[stopped at {MAX_GLOB_RESULTS} files; use a narrower pattern]"));
                }
                text
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("np-search-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::write(dir.join("src/lib.py"), "def clamp(x):\n    return x\n# TODO later\n").unwrap();
        fs::write(dir.join("src/other.rs"), "fn clamp() {}\n").unwrap();
        fs::write(dir.join("README.md"), "clamp docs\n").unwrap();
        fs::write(dir.join("target/skip.py"), "def clamp(): pass\n").unwrap();
        fs::write(dir.join("bin.dat"), b"clamp\0binary").unwrap();
        fs::write(dir.join(".gitignore"), "ignored.py\n").unwrap();
        fs::write(dir.join("ignored.py"), "def clamp(): pass\n").unwrap();
        fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn grep_finds_matches_and_skips_noise() {
        let root = fixture("grep");
        let out = grep_dir(&root, &root, "clamp", false, None, 100).unwrap();
        let joined = out.lines.join("\n");
        assert!(joined.contains("src/lib.py:1:"));
        assert!(joined.contains("src/other.rs:1:"));
        assert!(joined.contains("README.md:1:"));
        assert!(!joined.contains("target/"), "build dir must be skipped");
        assert!(!joined.contains("bin.dat"), "binary files must be skipped");
        assert!(!joined.contains("ignored.py"), ".gitignore must be honored");
        assert!(!out.truncated);
    }

    #[test]
    fn grep_supports_glob_case_and_limits() {
        let root = fixture("grep2");
        let out = grep_dir(&root, &root, "todo", true, Some("*.py"), 100).unwrap();
        assert_eq!(out.lines.len(), 1);
        assert!(out.lines[0].starts_with("src/lib.py:3:"));

        let out = grep_dir(&root, &root, "clamp", false, None, 1).unwrap();
        assert_eq!(out.lines.len(), 1);
        assert!(out.truncated);
    }

    #[test]
    fn grep_rejects_bad_regex() {
        let root = fixture("grep3");
        assert!(grep_dir(&root, &root, "(", false, None, 10).unwrap_err().contains("invalid regex"));
    }

    #[test]
    fn glob_matches_by_pattern() {
        let root = fixture("glob");
        let (files, _) = glob_dir(&root, &root, "**/*.py").unwrap();
        assert_eq!(files, vec!["src/lib.py".to_string()]);
        let (files, _) = glob_dir(&root, &root, "*.md").unwrap();
        assert_eq!(files, vec!["README.md".to_string()]);
        let (files, _) = glob_dir(&root, &root, "nothing*").unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn grep_args_accept_lenient_bool_and_number() {
        let a: GrepArgs = serde_json::from_str(
            r#"{"pattern":"x","ignore_case":"true","max_results":"25"}"#,
        )
        .unwrap();
        assert!(a.ignore_case);
        assert_eq!(a.max_results, Some(25));
    }
}
