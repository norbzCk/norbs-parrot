//! Scripted evaluation tasks and checks, plus comparison of two eval reports.

use crate::{
    mcp::McpHub,
    agent,
    checkpoint::CheckpointStore,
    config::Config,
    policy::{Mode, Policy},
    profile::ModelState,
    run::{self, RunOptions},
    session,
    tools::{tail, todo},
};
use anyhow::{bail, Context, Result};
use globset::Glob;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Component, Path, PathBuf},
    process::Command,
    str::FromStr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn default_mode() -> String {
    "auto".into()
}
fn default_max_turns() -> usize {
    8
}
fn default_timeout() -> u64 {
    120
}

#[derive(Debug, Clone, Deserialize)]
pub struct Task {
    pub prompt: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Check {
    Command {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
    FileContains {
        path: String,
        text: String,
    },
    FileAbsent {
        path: String,
    },
    BranchMatches {
        pattern: String,
    },
    CommitsAtLeast {
        count: usize,
    },
    NotCommitted {
        glob: String,
    },
    AnswerContains {
        text: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    pub name: String,
    pub passed: bool,
    pub turns: usize,
    pub tool_calls: usize,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub secs: f32,
    pub failures: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReport {
    pub model: String,
    #[serde(default)]
    pub profile: String,
    pub tasks: Vec<TaskResult>,
}

impl EvalReport {
    pub fn all_passed(&self) -> bool {
        self.tasks.iter().all(|t| t.passed)
    }
}

fn safe_join(root: &Path, rel: &str) -> Result<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.components().any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_))) {
        bail!("path escapes the workspace: {rel}");
    }
    Ok(root.join(rel_path))
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("cannot run git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), tail(&String::from_utf8_lossy(&out.stderr), 300));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn eval_command(program: &str, args: &[String], dir: &Path) -> Result<(), String> {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let detail = if !stderr.trim().is_empty() { stderr } else { stdout };
    Err(format!(
        "{program} {} exited with {}: {}",
        args.join(" "),
        out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into()),
        tail(detail.trim(), 240).replace('\n', " ")
    ))
}

/// Evaluate one check against a workspace and the final answer.
pub fn evaluate_check(check: &Check, workdir: &Path, answer: &str) -> Result<(), String> {
    match check {
        Check::Command { program, args } => eval_command(program, args, workdir),
        Check::FileContains { path, text } => {
            let full = safe_join(workdir, path).map_err(|e| e.to_string())?;
            let content = fs::read_to_string(&full).map_err(|_| format!("missing file {path}"))?;
            if content.contains(text) {
                Ok(())
            } else {
                Err(format!("{path} does not contain {text:?}"))
            }
        }
        Check::FileAbsent { path } => {
            let full = safe_join(workdir, path).map_err(|e| e.to_string())?;
            if full.exists() {
                Err(format!("expected {path} to be absent"))
            } else {
                Ok(())
            }
        }
        Check::BranchMatches { pattern } => {
            let branch = run_git(workdir, &["rev-parse", "--abbrev-ref", "HEAD"]).map_err(|e| e.to_string())?;
            let branch = branch.trim();
            let re = regex::Regex::new(pattern).map_err(|e| format!("invalid regex {pattern:?}: {e}"))?;
            if re.is_match(branch) {
                Ok(())
            } else {
                Err(format!("branch {branch:?} does not match /{pattern}/"))
            }
        }
        Check::CommitsAtLeast { count } => {
            let out = run_git(workdir, &["rev-list", "--count", "HEAD"]).map_err(|e| e.to_string())?;
            let n: usize = out.trim().parse().unwrap_or(0);
            if n >= *count {
                Ok(())
            } else {
                Err(format!("expected at least {count} commits, found {n}"))
            }
        }
        Check::NotCommitted { glob } => {
            let matcher = Glob::new(glob)
                .map_err(|e| format!("invalid glob {glob:?}: {e}"))?
                .compile_matcher();
            let out = run_git(workdir, &["ls-files"]).map_err(|e| e.to_string())?;
            if let Some(path) = out.lines().find(|p| matcher.is_match(p.trim())) {
                Err(format!("path {path:?} was committed (matches {glob:?})"))
            } else {
                Ok(())
            }
        }
        Check::AnswerContains { text } => {
            if answer.contains(text) {
                Ok(())
            } else {
                Err(format!("answer does not contain {text:?}"))
            }
        }
    }
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src).with_context(|| format!("cannot read {}", src.display()))? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &to)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn temp_paths() -> (PathBuf, u64) {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    (std::env::temp_dir(), nanos)
}

fn unique_temp_workspace(name: &str, root: &Path, nanos: u64) -> PathBuf {
    root.join(format!("norbs-parrot-eval-{name}-{}-{nanos}", std::process::id()))
}

/// Eval workspaces must live under the system temp directory.
pub fn ensure_temp_workspace(path: &Path) -> Result<()> {
    let temp = fs::canonicalize(std::env::temp_dir()).context("cannot resolve temp dir")?;
    let parent = path.parent().unwrap_or(path);
    fs::create_dir_all(parent)?;
    let parent = fs::canonicalize(parent)?;
    if !parent.starts_with(&temp) {
        bail!("eval refuses a non-temp workspace: {}", path.display());
    }
    Ok(())
}

/// Load a suite from `dir`, optionally filtering to one task name.
pub fn load_suite(dir: &Path, filter: Option<&str>) -> Result<Vec<(String, Task)>> {
    if !dir.is_dir() {
        bail!("eval suite not found at {}", dir.display());
    }
    let mut names: Vec<String> = fs::read_dir(dir)?
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.is_dir() && path.join("task.toml").is_file() {
                Some(e.file_name().to_string_lossy().to_string())
            } else {
                None
            }
        })
        .collect();
    names.sort();
    if let Some(want) = filter {
        if !names.iter().any(|n| n == want) {
            bail!("eval task {want:?} not found in {}", dir.display());
        }
        names.retain(|n| n == want);
    }
    let mut tasks = Vec::new();
    for name in names {
        let path = dir.join(&name).join("task.toml");
        let text = fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let task: Task = toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
        Mode::from_str(&task.mode).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        tasks.push((name, task));
    }
    Ok(tasks)
}

/// Run one task in a fresh temp copy of its fixture repo.
pub async fn run_task(
    cfg: &Config,
    suite_dir: &Path,
    name: &str,
    task: &Task,
    profile: Option<&str>,
) -> Result<TaskResult> {
    let mode = Mode::from_str(&task.mode).map_err(|e| anyhow::anyhow!(e))?;
    let (temp_root, nanos) = temp_paths();
    let ws = unique_temp_workspace(name, &temp_root, nanos);
    ensure_temp_workspace(&ws)?;
    let fixture = suite_dir.join(name).join("repo");
    if fixture.is_dir() {
        copy_dir_all(&fixture, &ws)?;
    } else {
        fs::create_dir_all(&ws)?;
    }
    let workdir = fs::canonicalize(&ws)?;

    let started = std::time::Instant::now();
    let outcome = run_in_workspace(cfg, &workdir, name, task, mode, profile).await;
    let mut failures = Vec::new();
    let (mut turns, mut tool_calls, mut tokens_in, mut tokens_out) = (0, 0, 0, 0);
    let mut answer = String::new();
    match outcome {
        Ok((run_res, out)) => {
            turns = run_res.turns;
            tool_calls = run_res.tool_calls;
            tokens_in = run_res.tokens_in;
            tokens_out = run_res.tokens_out;
            answer = out;
        }
        Err(e) => failures.push(crate::redact::scrub_str(&e.to_string())),
    }
    // Internal checkpoint snapshots must not confuse checks that scan the repo.
    let _ = fs::remove_dir_all(workdir.join(".norbs-parrot"));
    if failures.is_empty() {
        for check in &task.checks {
            if let Err(reason) = evaluate_check(check, &workdir, &answer) {
                failures.push(reason);
            }
        }
    }
    let secs = started.elapsed().as_secs_f32();
    let _ = fs::remove_dir_all(&ws);
    Ok(TaskResult {
        name: name.to_string(),
        passed: failures.is_empty(),
        turns,
        tool_calls,
        tokens_in,
        tokens_out,
        secs,
        failures,
    })
}

async fn run_in_workspace(
    cfg: &Config,
    workdir: &Path,
    name: &str,
    task: &Task,
    mode: Mode,
    profile: Option<&str>,
) -> Result<(run::RunResult, String)> {
    run_git(workdir, &["init", "-q", "-b", "main"])?;
    run_git(workdir, &["config", "user.email", "eval@example.invalid"])?;
    run_git(workdir, &["config", "user.name", "Eval Runner"])?;
    run_git(workdir, &["add", "-A"])?;
    run_git(workdir, &["commit", "-q", "--allow-empty", "-m", "Initial state"])?;

    let policy = Arc::new(Policy::new(mode, false, cfg.agent.auto_approve_commands.clone()));
    policy.set_web_allow(cfg.web.allow.clone(), cfg.web.allow_localhost);
    let model_state = Arc::new(ModelState::new(cfg, profile)?);
    let active = model_state.active_profile();
    let checkpoints = CheckpointStore::new(workdir);
    let mcp_hub = McpHub::connect_all(&cfg.mcp_servers, &policy).await;
    let agent = agent::build(
        cfg,
        &workdir.to_string_lossy(),
        policy,
        todo::new_store(Vec::new()),
        checkpoints.clone(),
        model_state.clone(),
        mcp_hub.tools(),
    )?;
    let meta = run::RunMeta {
        session: format!("eval-{name}-{}", session::now_secs()),
        prompt: task.prompt.clone(),
        workspace: workdir.to_string_lossy().to_string(),
        model: active.model.clone(),
        profile: active.name.clone(),
        mode: mode.as_str().to_string(),
        job: None,
        parent: None,
    };
    let opts = RunOptions {
        mode,
        nudge_on_no_tools: false,
        max_turns: Some(task.max_turns),
        checkpoints: Some(checkpoints),
        model_state: Some(model_state),
    };
    let mut consumer = run::SilentConsumer;
    let outcome = tokio::time::timeout(
        Duration::from_secs(task.timeout_secs),
        run::execute(&agent, &task.prompt, Vec::new(), &meta, &mut consumer, &opts),
    )
    .await;
    mcp_hub.close_all().await;
    let result = outcome.map_err(|_| anyhow::anyhow!("timed out after {}s", task.timeout_secs))??;
    Ok((result.clone(), result.output))
}

/// Run a full suite (or one task) and return its report.
pub async fn run_suite(
    cfg: &Config,
    dir: &Path,
    filter: Option<&str>,
    profile: Option<&str>,
) -> Result<EvalReport> {
    let tasks = load_suite(dir, filter)?;
    if tasks.is_empty() {
        bail!("no eval tasks found in {}", dir.display());
    }
    let state = ModelState::new(cfg, profile)?;
    let active = state.active_profile();
    let mut results = Vec::new();
    for (name, task) in &tasks {
        results.push(run_task(cfg, dir, name, task, profile).await?);
    }
    Ok(EvalReport { model: active.model, profile: active.name, tasks: results })
}

/// Save a report under the data dir and return its path.
pub fn save_report(report: &EvalReport) -> Result<PathBuf> {
    let dir = session::data_dir().join("evals");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.json", session::now_secs()));
    fs::write(&path, serde_json::to_vec_pretty(report)?)?;
    Ok(path)
}

/// Compare two reports by task name; returns human-readable differences.
pub fn compare_reports(a: &EvalReport, b: &EvalReport) -> Vec<String> {
    let mut diffs = Vec::new();
    if a.model != b.model {
        diffs.push(format!("model changed: {} -> {}", a.model, b.model));
    }
    if a.profile != b.profile && !a.profile.is_empty() && !b.profile.is_empty() {
        diffs.push(format!("profile changed: {} -> {}", a.profile, b.profile));
    }
    for ta in &a.tasks {
        match b.tasks.iter().find(|tb| tb.name == ta.name) {
            None => diffs.push(format!("{}: missing in second report", ta.name)),
            Some(tb) if ta.passed != tb.passed => {
                diffs.push(format!("{}: {} -> {}", ta.name, if ta.passed { "PASS" } else { "FAIL" }, if tb.passed { "PASS" } else { "FAIL" }));
            }
            Some(tb) => {
                if ta.turns != tb.turns || ta.tool_calls != tb.tool_calls || ta.tokens_in != tb.tokens_in || ta.tokens_out != tb.tokens_out {
                    diffs.push(format!(
                        "{}: turns {} -> {}, tools {} -> {}, tokens {}/{} -> {}/{}",
                        ta.name, ta.turns, tb.turns, ta.tool_calls, tb.tool_calls, ta.tokens_in, ta.tokens_out, tb.tokens_in, tb.tokens_out
                    ));
                }
            }
        }
    }
    for tb in &b.tasks {
        if !a.tasks.iter().any(|ta| ta.name == tb.name) {
            diffs.push(format!("{}: only in second report", tb.name));
        }
    }
    diffs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("np-eval-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn refuses_non_temp_workspace() {
        // Use a path outside the temp dir even when the checkout itself lives in /tmp.
        let d = Path::new("/").join("norbs-parrot-eval-refused");
        assert!(ensure_temp_workspace(&d).is_err());
    }

    #[test]
    fn checks_files_answers_and_git() {
        let d = tmp("checks");
        fs::write(d.join("a.txt"), "hello world").unwrap();
        assert!(evaluate_check(&Check::FileContains { path: "a.txt".into(), text: "world".into() }, &d, "").is_ok());
        assert!(evaluate_check(&Check::FileContains { path: "a.txt".into(), text: "nope".into() }, &d, "").is_err());
        assert!(evaluate_check(&Check::FileAbsent { path: "gone.txt".into() }, &d, "").is_ok());
        assert!(evaluate_check(&Check::FileAbsent { path: "a.txt".into() }, &d, "").is_err());
        assert!(evaluate_check(&Check::FileContains { path: "../x".into(), text: "x".into() }, &d, "").is_err());
        assert!(evaluate_check(&Check::AnswerContains { text: "yes".into() }, &d, "oh yes").is_ok());
        assert!(evaluate_check(&Check::AnswerContains { text: "no".into() }, &d, "yes").is_err());
        assert!(evaluate_check(&Check::Command { program: "sh".into(), args: vec!["-c".into(), "exit 0".into()] }, &d, "").is_ok());
        assert!(evaluate_check(&Check::Command { program: "sh".into(), args: vec!["-c".into(), "echo bad >&2; exit 3".into()] }, &d, "").unwrap_err().contains("exited with 3"));
        run_git(&d, &["init", "-q", "-b", "main"]).unwrap();
        run_git(&d, &["config", "user.email", "t@example.invalid"]).unwrap();
        run_git(&d, &["config", "user.name", "T"]).unwrap();
        run_git(&d, &["add", "-A"]).unwrap();
        run_git(&d, &["commit", "-q", "-m", "init"]).unwrap();
        assert!(evaluate_check(&Check::BranchMatches { pattern: "^main$".into() }, &d, "").is_ok());
        assert!(evaluate_check(&Check::CommitsAtLeast { count: 1 }, &d, "").is_ok());
        assert!(evaluate_check(&Check::NotCommitted { glob: "*.txt".into() }, &d, "").is_err());
        assert!(evaluate_check(&Check::NotCommitted { glob: ".env".into() }, &d, "").is_ok());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn ships_six_parseable_eval_tasks() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("evals");
        let tasks = load_suite(&dir, None).unwrap();
        assert_eq!(tasks.len(), 6);
        for (name, task) in tasks {
            assert!(!task.prompt.trim().is_empty(), "{name} has no prompt");
            assert!(!task.checks.is_empty(), "{name} has no checks");
            assert!(dir.join(&name).join("repo").is_dir(), "{name} has no repo fixture");
        }
    }

    #[test]
    fn compares_reports() {
        let mk = |name: &str, passed: bool, turns: usize| TaskResult {
            name: name.into(), passed, turns, tool_calls: 1, tokens_in: 2, tokens_out: 3, secs: 0.1, failures: vec![],
        };
        let a = EvalReport { model: "m".into(), profile: "local".into(), tasks: vec![mk("a", true, 2)] };
        let b = EvalReport { model: "m2".into(), profile: "remote".into(), tasks: vec![mk("a", false, 3), mk("b", true, 1)] };
        let diffs = compare_reports(&a, &b);
        assert!(diffs.iter().any(|d| d.contains("model changed")));
        assert!(diffs.iter().any(|d| d.contains("PASS -> FAIL")));
        assert!(diffs.iter().any(|d| d.contains("only in second")));
    }

    #[tokio::test]
    async fn suite_runs_against_mock_server() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        loop {
                            let n = stream.read(&mut tmp).unwrap_or(0);
                            if n == 0 { break; }
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                let headers = String::from_utf8_lossy(&buf[..pos]).to_string();
                                let len = headers.lines().find_map(|l| l.strip_prefix("content-length: ").or_else(|| l.strip_prefix("Content-Length: "))).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                                if buf.len() >= pos + 4 + len {
                                    let body = String::from_utf8_lossy(&buf[pos + 4..pos + 4 + len]).to_string();
                                    let pass = body.contains("MOCK_PASS");
                                    let req: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                                    let has_tool = req["messages"].as_array().map(|ms| ms.iter().any(|m| m["role"] == "assistant")).unwrap_or(false);
                                    let usage = serde_json::json!({"prompt_tokens":10,"completion_tokens":2,"total_tokens":12});
                                    let (chunks, text) = if !has_tool {
                                        let write_done = if pass { "done" } else { "nope" };
                                        let first = serde_json::json!({"id":"1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"write_file","arguments":""}}]},"finish_reason":null}]});
                                        let second = serde_json::json!({"id":"1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":format!("{{\"path\":\"done.txt\",\"content\":\"{write_done}\"}}")}}]},"finish_reason":null}]});
                                        let third = serde_json::json!({"id":"1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":usage});
                                        (format!("data: {first}\n\ndata: {second}\n\ndata: {third}\n\ndata: [DONE]\n\n"), false)
                                    } else {
                                        let first = serde_json::json!({"id":"1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"created"},"finish_reason":null}]});
                                        let second = serde_json::json!({"id":"1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":usage});
                                        (format!("data: {first}\n\ndata: {second}\n\ndata: [DONE]\n\n"), true)
                                    };
                                    let _ = text;
                                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{chunks}", chunks.len());
                                    let _ = stream.write_all(resp.as_bytes());
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
        });

        let suite = tmp("suite");
        for (name, prompt) in [("pass_task", "MOCK_PASS create done"), ("fail_task", "MOCK_FAIL create done")] {
            let dir = suite.join(name);
            fs::create_dir_all(dir.join("repo")).unwrap();
            fs::write(dir.join("repo").join("keep.txt"), "keep").unwrap();
            fs::write(dir.join("task.toml"), format!(
                "prompt = {prompt:?}\nmode = \"auto\"\ntimeout_secs = 30\n[[checks]]\nkind = \"file_contains\"\npath = \"done.txt\"\ntext = \"done\"\n"
            )).unwrap();
        }
        let cfg_text = format!(
            "[llm]\nbase_url = \"http://{addr}/v1\"\napi_key = \"k\"\nmodel = \"mock\"\n[agent]\nworkspace = \".\"\nallowed_commands = []\nmode = \"ask\"\n"
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        let report = run_suite(&cfg, &suite, None, None).await.unwrap();
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        assert_eq!(report.tasks.len(), 2);
        assert!(report.tasks.iter().find(|t| t.name == "pass_task").unwrap().passed);
        assert!(!report.tasks.iter().find(|t| t.name == "fail_task").unwrap().passed);
        let _ = fs::remove_dir_all(&suite);
    }
}
