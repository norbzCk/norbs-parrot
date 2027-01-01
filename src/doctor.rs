//! `norbs-parrot doctor`: PASS/WARN/FAIL diagnostics with one-line fixes.

use crate::{
    config::Config,
    mcp::McpHub,
    policy::{Mode, Policy},
    profile, redact, session,
};
use anyhow::Result;
use serde::Serialize;
use serde_json::json;
use std::{path::Path, sync::Arc, time::Duration};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Status {
    Pass,
    Warn,
    Fail,
}

impl Status {
    fn as_str(&self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Warn => "WARN",
            Status::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub detail: String,
    pub fix: Option<String>,
}

impl Check {
    fn pass(name: &str, detail: impl Into<String>) -> Self {
        Self { name: name.into(), status: Status::Pass, detail: detail.into(), fix: None }
    }
    fn warn(name: &str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self { name: name.into(), status: Status::Warn, detail: detail.into(), fix: Some(fix.into()) }
    }
    fn fail(name: &str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self { name: name.into(), status: Status::Fail, detail: detail.into(), fix: Some(fix.into()) }
    }
}

#[derive(Serialize)]
struct Report {
    ok: bool,
    checks: Vec<Check>,
}

/// Run all diagnostics. Returns `true` when any check is FAIL.
pub async fn run(config_path: &Path, cfg_result: Result<Config>, json_output: bool) -> Result<bool> {
    let mut checks = Vec::new();
    let cfg = match cfg_result {
        Ok(cfg) => {
            checks.push(Check::pass("config", format!("parsed {}", config_path.display())));
            Some(cfg)
        }
        Err(e) => {
            checks.push(Check::fail(
                "config",
                redact::scrub_str(&format!("{e:#}")),
                "fix the TOML/config error shown above, then rerun doctor",
            ));
            None
        }
    };

    if let Some(cfg) = &cfg {
        checks.extend(environment_checks(cfg).await);
    } else {
        checks.push(check_data_dir());
        checks.push(check_git_binary());
    }

    let failed = checks.iter().any(|c| c.status == Status::Fail);
    if json_output {
        for c in &mut checks {
            c.detail = redact::scrub_str(&c.detail);
            if let Some(fix) = &mut c.fix {
                *fix = redact::scrub_str(fix);
            }
        }
        let report = Report { ok: !failed, checks };
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        for c in &checks {
            println!(
                "  {:<4} {:<18} {}",
                c.status.as_str(),
                c.name,
                redact::scrub_str(&c.detail)
            );
            if let Some(fix) = &c.fix {
                println!("       fix: {}", redact::scrub_str(fix));
            }
        }
    }
    Ok(failed)
}

fn check_data_dir() -> Check {
    let dir = session::data_dir();
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let probe = dir.join(format!(".doctor-write-{}", std::process::id()));
        std::fs::write(&probe, b"ok")?;
        std::fs::remove_file(&probe)?;
        Ok(())
    })();
    match result {
        Ok(()) => Check::pass("data_dir", format!("writable: {}", dir.display())),
        Err(e) => Check::fail(
            "data_dir",
            format!("{} is not writable: {e}", dir.display()),
            "check permissions or set XDG_DATA_HOME to a writable directory",
        ),
    }
}

fn cmd_output(program: &str, args: &[&str], cwd: Option<&Path>) -> Option<String> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let out = cmd.output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn check_git_binary() -> Check {
    match cmd_output("git", &["--version"], None) {
        Some(v) => Check::pass("git", v),
        None => Check::fail("git", "git is not installed or not on PATH", "install git and ensure it is on PATH"),
    }
}

async fn environment_checks(cfg: &Config) -> Vec<Check> {
    let mut checks = Vec::new();
    let profiles = profile::resolve_profiles(cfg);
    let active = profiles
        .iter()
        .find(|p| p.name == cfg.default_profile)
        .cloned()
        .unwrap_or_else(|| profiles[0].clone());

    // LLM reachable + model listed.
    let models = tokio::time::timeout(
        Duration::from_secs(10),
        crate::agent::client_for_profile(&active).list_models(),
    )
    .await;
    match models {
        Err(_) => checks.push(Check::fail(
            "llm",
            format!("{} did not answer within 10s", active.base_url),
            "start the server (e.g. LM Studio) and check base_url",
        )),
        Ok(Err(e)) => checks.push(Check::fail(
            "llm",
            format!("cannot reach {}: {}", active.base_url, redact::scrub_str(&e.to_string())),
            "start the server and verify base_url/api_key",
        )),
        Ok(Ok(list)) => {
            checks.push(Check::pass(
                "llm",
                format!("{} reachable ({} model(s))", active.base_url, list.data.len()),
            ));
            if list.data.iter().any(|m| m.id == active.model) {
                checks.push(Check::pass(
                    "model",
                    format!("'{}' is served (profile {})", active.model, active.name),
                ));
            } else {
                let ids: Vec<String> = list.data.iter().take(6).map(|m| m.id.clone()).collect();
                checks.push(Check::fail(
                    "model",
                    format!(
                        "configured model '{}' is not listed (available: {})",
                        active.model,
                        if ids.is_empty() { "none".into() } else { ids.join(", ") }
                    ),
                    "run `norbs-parrot models` and copy an exact id into your config",
                ));
            }
        }
    }

    // Tool-call probe against the configured default profile.
    checks.push(probe_tool_call(&active).await);

    // Workspace and git repo.
    let expanded_workspace = crate::config::expand_tilde(&cfg.agent.workspace);
    let workspace = Path::new(&expanded_workspace);
    if !workspace.exists() {
        checks.push(Check::fail(
            "workspace",
            format!("{} does not exist", workspace.display()),
            "set [agent] workspace to an existing project folder",
        ));
    } else if !workspace.is_dir() {
        checks.push(Check::fail(
            "workspace",
            format!("{} is not a directory", workspace.display()),
            "set [agent] workspace to a project folder",
        ));
    } else {
        checks.push(Check::pass("workspace", workspace.display().to_string()));
        if cmd_output("git", &["rev-parse", "--is-inside-work-tree"], Some(workspace)).as_deref()
            == Some("true")
        {
            checks.push(Check::pass("git_repo", "workspace is a git repository"));
        } else {
            checks.push(Check::warn(
                "git_repo",
                "workspace is not a git repository",
                "run `git init` in the workspace if you want branches, commits and checkpoints",
            ));
        }
    }

    // git identity.
    let name = cmd_output("git", &["config", "--get", "user.name"], Some(workspace));
    let email = cmd_output("git", &["config", "--get", "user.email"], Some(workspace));
    match (name.filter(|s| !s.is_empty()), email.filter(|s| !s.is_empty())) {
        (Some(n), Some(e)) => checks.push(Check::pass("git_identity", format!("{n} <{e}>"))),
        _ => checks.push(Check::warn(
            "git_identity",
            "git user.name/user.email is not configured",
            "run `git config --global user.name \"Your Name\"` and set user.email too",
        )),
    }

    checks.push(check_data_dir());
    checks.push(check_git_binary());

    // Remote profile env vars.
    let mut missing_remote = Vec::new();
    for p in &cfg.profiles {
        if !p.remote {
            continue;
        }
        match p.api_key_env.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(env_name) => {
                let set = std::env::var(env_name).map(|v| !v.trim().is_empty()).unwrap_or(false);
                if !set {
                    missing_remote.push((p.name.clone(), Some(env_name.to_string()), None));
                }
            }
            None => missing_remote.push((p.name.clone(), None, Some("add api_key_env = \"...\" to the profile"))),
        }
    }
    if missing_remote.is_empty() {
        checks.push(Check::pass("remote_profiles", "all remote profile keys are available"));
    } else {
        for (name, env, add) in missing_remote {
            let (detail, fix) = match (env, add) {
                (Some(env), _) => (
                    format!("profile '{name}' needs environment variable {env}, which is not set"),
                    format!("export {env}=... before using profile '{name}'"),
                ),
                (None, Some(fix)) => (
                    format!("profile '{name}' is remote but has no api_key_env"),
                    fix.to_string(),
                ),
                _ => unreachable!(),
            };
            checks.push(Check::warn("remote_profiles", detail, fix));
        }
    }

    // Enabled MCP servers.
    let policy = Arc::new(Policy::new(Mode::Plan, false, cfg.agent.auto_approve_commands.clone()));
    policy.set_web_allow(cfg.web.allow.clone(), cfg.web.allow_localhost);
    let enabled_count = cfg.mcp_servers.iter().filter(|m| m.enabled).count();
    if enabled_count == 0 {
        checks.push(Check::pass("mcp", "no enabled MCP servers configured"));
    } else {
        let hub = McpHub::connect_all(&cfg.mcp_servers, &policy).await;
        let statuses = hub.statuses();
        for s in statuses.into_iter().filter(|s| s.enabled) {
            if s.connected {
                checks.push(Check::pass(
                    "mcp",
                    format!("{} connected ({} tool(s))", s.name, s.tools.len()),
                ));
            } else {
                checks.push(Check::fail(
                    "mcp",
                    format!(
                        "{} failed to connect: {}",
                        s.name,
                        redact::scrub_str(s.error.as_deref().unwrap_or("unknown error"))
                    ),
                    "check the server command/url and credentials, then run `/mcp reconnect NAME`",
                ));
            }
        }
        hub.close_all().await;
    }

    checks
}

async fn probe_tool_call(profile: &crate::profile::ResolvedProfile) -> Check {
    let url = format!("{}/chat/completions", profile.base_url.trim_end_matches('/'));
    let body = json!({
        "model": profile.model,
        "messages": [{
            "role": "user",
            "content": "DOCTOR_PROBE: call the doctor_probe tool with ok=true. Do not answer with text."
        }],
        "tools": [{
            "type": "function",
            "function": {
                "name": "doctor_probe",
                "description": "Health check probe; call it when asked.",
                "parameters": {
                    "type": "object",
                    "properties": { "ok": { "type": "boolean" } },
                    "required": ["ok"]
                }
            }
        }],
        "tool_choice": "auto",
        "max_tokens": 64,
        "stream": false
    });
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(e) => return Check::fail("tool_probe", format!("client error: {e}"), "check network setup"),
    };
    let mut req = client.post(&url).json(&body);
    if !profile.api_key.trim().is_empty() {
        req = req.bearer_auth(&profile.api_key);
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return Check::fail(
                "tool_probe",
                format!("probe request failed: {}", redact::scrub_str(&e.without_url().to_string())),
                "start the model server and verify base_url",
            )
        }
    };
    if !resp.status().is_success() {
        return Check::fail(
            "tool_probe",
            format!("probe returned HTTP {}", resp.status().as_u16()),
            "check the model id and server logs",
        );
    }
    let value: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            return Check::fail(
                "tool_probe",
                format!("probe returned invalid JSON: {e}"),
                "use an OpenAI-compatible chat completions server",
            )
        }
    };
    let called = value
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("tool_calls"))
        .and_then(|t| t.as_array())
        .map(|arr| {
            arr.iter().any(|call| {
                call.get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|n| n.as_str())
                    == Some("doctor_probe")
            })
        })
        .unwrap_or(false);
    if called {
        Check::pass("tool_probe", "model returned the expected scripted tool call")
    } else {
        Check::fail(
            "tool_probe",
            "model replied without calling doctor_probe",
            "use a tool-capable model and check that the server supports OpenAI tools",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    fn mock_server(call_tool: bool) -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                let mut stream = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(500)));
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let req = String::from_utf8_lossy(&buf);
                let body = if req.starts_with("GET /v1/models") {
                    json!({"object":"list","data":[{"id":"m","object":"model","owned_by":"mock"}]}).to_string()
                } else if call_tool {
                    json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"1","type":"function","function":{"name":"doctor_probe","arguments":"{\"ok\":true}"}}]}}]}).to_string()
                } else {
                    json!({"choices":[{"message":{"role":"assistant","content":"hello"}}]}).to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (format!("http://{}", addr), stop, handle)
    }

    #[test]
    fn tool_probe_passes_and_fails() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (base, stop, handle) = mock_server(true);
        let prof = crate::profile::ResolvedProfile {
            name: "local".into(),
            base_url: format!("{base}/v1"),
            api_key: "k".into(),
            model: "m".into(),
            temperature: 0.2,
            max_turns: 1,
            history_budget_chars: 1000,
            remote: false,
        };
        let c = rt.block_on(probe_tool_call(&prof));
        assert_eq!(c.status, Status::Pass);
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();

        let (base, stop, handle) = mock_server(false);
        let prof = crate::profile::ResolvedProfile { base_url: format!("{base}/v1"), ..prof };
        let c = rt.block_on(probe_tool_call(&prof));
        assert_eq!(c.status, Status::Fail);
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }
}
