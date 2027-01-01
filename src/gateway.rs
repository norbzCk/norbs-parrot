//! Messaging gateway: authenticated HTTP `POST /message` plus Telegram long
//! polling, so you can ask the agent for work from your phone. Runs are
//! unattended (default plan mode), share per-conversation history in memory,
//! and are serialized so prompts/sessions never race.

use crate::{
    agent,
    checkpoint::CheckpointStore,
    config::Config,
    delivery,
    mcp::McpHub,
    policy::{Mode, Policy},
    profile::ModelState,
    redact, run, session,
    tools::todo,
};
use anyhow::{anyhow, Result};
use rig::completion::Message;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const MAX_HTTP_HEAD: usize = 32 * 1024;
const MAX_HTTP_BODY: usize = 64 * 1024;
const MAX_INPUT_CHARS: usize = 8_000;
const MAX_SESSION_KEY_CHARS: usize = 64;
const MAX_SESSIONS: usize = 64;

struct GatewayState {
    cfg: Config,
    workspace: String,
    mode: Mode,
    profile: Option<String>,
    token: Option<String>,
    sessions: tokio::sync::Mutex<HashMap<String, Vec<Message>>>,
    run_lock: tokio::sync::Mutex<()>,
}

impl GatewayState {
    fn new(cfg: Config) -> Result<Arc<Self>> {
        let mode: Mode = cfg
            .gateway
            .mode
            .parse()
            .map_err(|e: String| anyhow!("[gateway] mode: {e}"))?;
        let workspace = crate::config::expand_tilde(&cfg.agent.workspace);
        let token = std::env::var(cfg.gateway.token_env.trim()).ok().filter(|v| !v.trim().is_empty());
        if let Some(t) = &token {
            redact::register_secret(t);
        }
        let profile = cfg
            .gateway
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string);
        Ok(Arc::new(Self {
            cfg,
            workspace,
            mode,
            profile,
            token,
            sessions: tokio::sync::Mutex::new(HashMap::new()),
            run_lock: tokio::sync::Mutex::new(()),
        }))
    }

    async fn reset_session(&self, key: &str) {
        self.sessions.lock().await.remove(key);
    }

    async fn run_message(&self, session_key: &str, text: &str) -> Result<String, String> {
        let task = text.trim();
        if task.is_empty() {
            return Err("message text must not be empty".into());
        }
        if task.chars().count() > MAX_INPUT_CHARS {
            return Err(format!("message is too long (max {MAX_INPUT_CHARS} chars)"));
        }
        let key = if session_key.trim().is_empty() { "default" } else { session_key.trim() };
        if key.chars().count() > MAX_SESSION_KEY_CHARS || !key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.')) {
            return Err("session key may only contain letters, digits, ':', '-', '_' and '.' (max 64 chars)".into());
        }

        let _run_guard = self.run_lock.lock().await;
        let mut history = {
            let sessions = self.sessions.lock().await;
            sessions.get(key).cloned().unwrap_or_default()
        };
        let model_state = Arc::new(
            ModelState::new(&self.cfg, self.profile.as_deref()).map_err(|e| e.to_string())?,
        );
        session::trim_history(&mut history, model_state.active_profile().history_budget_chars);

        let policy = Arc::new(Policy::new(
            self.mode,
            false,
            self.cfg.agent.auto_approve_commands.clone(),
        ));
        policy.set_web_allow(self.cfg.web.allow.clone(), self.cfg.web.allow_localhost);
        policy.set_allow_unattended_escalation(self.cfg.gateway.allow_escalation);
        let active = model_state.active_profile();
        let checkpoints = CheckpointStore::new(Path::new(&self.workspace));
        let mcp_hub = McpHub::connect_all(&self.cfg.mcp_servers, &policy).await;
        let built = agent::build(
            &self.cfg,
            &self.workspace,
            policy,
            todo::new_store(Vec::new()),
            checkpoints.clone(),
            model_state.clone(),
            mcp_hub.tools(),
        );
        let outcome = match built {
            Ok(agent) => {
                let meta = run::RunMeta {
                    session: session::new_session_id(),
                    prompt: task.to_string(),
                    workspace: self.workspace.clone(),
                    mode: self.mode.as_str().to_string(),
                    model: active.model.clone(),
                    profile: active.name.clone(),
                    job: Some("gateway".into()),
                    parent: None,
                };
                let mut consumer = run::SilentConsumer;
                let opts = run::RunOptions {
                    mode: self.mode,
                    nudge_on_no_tools: self.cfg.agent.nudge_on_no_tools,
                    max_turns: None,
                    checkpoints: Some(checkpoints.clone()),
                    model_state: Some(model_state.clone()),
                };
                run::execute(&agent, task, history.clone(), &meta, &mut consumer, &opts)
                    .await
                    .map_err(|e| redact::scrub_str(&e.to_string()))
                    .map(|res| (meta.session, res))
            }
            Err(e) => Err(redact::scrub_str(&e.to_string())),
        };
        mcp_hub.close_all().await;
        match outcome {
            Ok((session_id, res)) => {
                let mut updated = history;
                updated.extend(res.messages.iter().cloned());
                session::trim_history(&mut updated, model_state.active_profile().history_budget_chars);
                {
                    let mut sessions = self.sessions.lock().await;
                    if sessions.len() >= MAX_SESSIONS && !sessions.contains_key(key) {
                        if let Some(oldest) = sessions.keys().next().cloned() {
                            sessions.remove(&oldest);
                        }
                    }
                    sessions.insert(key.to_string(), updated.clone());
                }
                let _ = session::save(
                    &session_id,
                    &self.workspace,
                    &model_state.active_profile().model,
                    &updated,
                    &[],
                    &checkpoints.entries(),
                );
                Ok(redact::scrub_str(&res.output))
            }
            Err(e) => Err(e),
        }
    }
}

fn ct_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn parse_request_head(head: &str) -> Result<(String, String, HashMap<String, String>), String> {
    let mut lines = head.split("\r\n");
    let first = lines.next().ok_or_else(|| "empty request".to_string())?;
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let path = parts.next().unwrap_or("").to_string();
    if method.is_empty() || path.is_empty() {
        return Err("malformed request line".into());
    }
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err("malformed header".into());
        };
        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }
    Ok((method, path, headers))
}

async fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .map_err(|_| "request timed out".to_string())?
            .map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            return Err("empty request".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
        if buf.len() > MAX_HTTP_HEAD {
            return Err("request headers too large".into());
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let (method, path, headers) = parse_request_head(&head)?;
    if headers.get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        return Err("chunked request bodies are not supported".into());
    }
    let len = match headers.get("content-length") {
        Some(v) => v.parse::<usize>().map_err(|_| "invalid Content-Length".to_string())?,
        None => 0,
    };
    if len > MAX_HTTP_BODY {
        return Err("request body too large".into());
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < len {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .map_err(|_| "request body timed out".to_string())?
            .map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            return Err("incomplete request body".into());
        }
        body.extend_from_slice(&tmp[..n]);
        if body.len() > MAX_HTTP_BODY {
            return Err("request body too large".into());
        }
    }
    body.truncate(len);
    Ok(HttpRequest { method, path, headers, body })
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    payload: &Value,
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let body = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.write_all(&body).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())
}

fn bearer_token(req: &HttpRequest) -> Option<&str> {
    let header = req.headers.get("authorization")?.trim();
    let (scheme, rest) = header.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        Some(rest.trim())
    } else {
        None
    }
}

async fn handle_http(stream: &mut TcpStream, state: &Arc<GatewayState>) {
    let req = match read_http_request(stream).await {
        Ok(r) => r,
        Err(e) => {
            let _ = write_http_response(stream, 400, &json!({ "ok": false, "error": redact::scrub_str(&e) })).await;
            return;
        }
    };
    let (status, payload) = match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => (200, json!({ "ok": true })),
        ("POST", "/message") => {
            let Some(expected) = state.token.as_deref() else {
                return {
                    let _ = write_http_response(
                        stream,
                        503,
                        &json!({ "ok": false, "error": "gateway token is not configured" }),
                    )
                    .await;
                };
            };
            if !bearer_token(&req).is_some_and(|t| ct_eq(t, expected)) {
                (401, json!({ "ok": false, "error": "unauthorized" }))
            } else {
                match serde_json::from_slice::<Value>(&req.body) {
                    Ok(v) => {
                        let text = v.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
                        let session_key = v
                            .get("session")
                            .and_then(Value::as_str)
                            .unwrap_or("default")
                            .trim()
                            .to_string();
                        match state.run_message(&session_key, &text).await {
                            Ok(reply) => (200, json!({ "ok": true, "reply": reply, "session": session_key })),
                            Err(e) => (500, json!({ "ok": false, "error": redact::scrub_str(&e) })),
                        }
                    }
                    Err(_) => (400, json!({ "ok": false, "error": "body must be JSON: {\"text\": \"...\"}" })),
                }
            }
        }
        ("GET", "/") | ("GET", "/message") => (405, json!({ "ok": false, "error": "use POST /message or GET /health" })),
        _ => (404, json!({ "ok": false, "error": "not found" })),
    };
    let _ = write_http_response(stream, status, &payload).await;
}

async fn serve_http(listener: TcpListener, state: Arc<GatewayState>) {
    loop {
        match listener.accept().await {
            Ok((mut stream, _)) => {
                let state = state.clone();
                tokio::spawn(async move {
                    let _ = handle_http(&mut stream, &state).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

fn parse_telegram_updates(body: &str) -> Result<Vec<(i64, i64, String)>, String> {
    let value: Value = serde_json::from_str(body).map_err(|e| format!("bad Telegram JSON: {e}"))?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        let desc = value.get("description").and_then(Value::as_str).unwrap_or("unknown error");
        return Err(format!("Telegram API error: {desc}"));
    }
    let mut out = Vec::new();
    if let Some(items) = value.get("result").and_then(Value::as_array) {
        for item in items {
            let Some(update_id) = item.get("update_id").and_then(Value::as_i64) else { continue };
            let Some(msg) = item.get("message") else { continue };
            let Some(chat_id) = msg.get("chat").and_then(|c| c.get("id")).and_then(Value::as_i64) else { continue };
            let Some(text) = msg.get("text").and_then(Value::as_str) else { continue };
            out.push((update_id, chat_id, text.to_string()));
        }
    }
    Ok(out)
}

fn allowed_chat(cfg: &Config, chat_id: i64) -> bool {
    cfg.gateway
        .telegram_allowed_chat_ids
        .iter()
        .any(|id| id.trim().parse::<i64>().ok() == Some(chat_id))
}

fn offset_path() -> PathBuf {
    session::data_dir().join("gateway").join("telegram.offset")
}

fn load_offset() -> i64 {
    std::fs::read_to_string(offset_path())
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

fn save_offset(offset: i64) {
    let path = offset_path();
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_ok() {
            let _ = std::fs::write(path, format!("{offset}\n"));
        }
    }
}

fn scrub_telegram_error(text: &str, token: &str) -> String {
    redact::scrub_str(&text.replace(token, "[redacted]"))
}

async fn telegram_loop(state: Arc<GatewayState>, token: String, poll_secs: u64) {
    let api_base = state.cfg.gateway.telegram_api_base.trim_end_matches('/').to_string();
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(poll_secs + 5))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            println!("[gateway] Telegram client error: {}", scrub_telegram_error(&e.to_string(), &token));
            return;
        }
    };
    let mut offset = load_offset();
    loop {
        let url = format!("{api_base}/bot{token}/getUpdates");
        let request = client
            .get(&url)
            .query(&[("offset", offset.to_string()), ("timeout", poll_secs.to_string())])
            .send()
            .await;
        match request {
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    println!(
                        "[gateway] Telegram getUpdates HTTP {}: {}",
                        status.as_u16(),
                        scrub_telegram_error(&body.chars().take(200).collect::<String>(), &token)
                    );
                } else {
                    match parse_telegram_updates(&body) {
                        Ok(updates) => {
                            let mut changed = false;
                            for (update_id, chat_id, text) in updates {
                                if update_id >= offset {
                                    offset = update_id + 1;
                                    changed = true;
                                }
                                if !allowed_chat(&state.cfg, chat_id) {
                                    continue;
                                }
                                let key = format!("telegram:{chat_id}");
                                let trimmed = text.trim();
                                let reply = if trimmed == "/start" || trimmed == "/help" {
                                    "Send a task for the agent. Commands: /new (reset conversation), /help.".to_string()
                                } else if trimmed.starts_with("/new") {
                                    state.reset_session(&key).await;
                                    "Started a new conversation.".to_string()
                                } else if trimmed.is_empty() {
                                    "Send a non-empty task.".to_string()
                                } else {
                                    match state.run_message(&key, trimmed).await {
                                        Ok(r) if r.trim().is_empty() => "(agent returned no text)".to_string(),
                                        Ok(r) => r,
                                        Err(e) => format!("ERROR: {}", redact::scrub_str(&e)),
                                    }
                                };
                                if let Err(e) = delivery::send_telegram(
                                    &api_base,
                                    &token,
                                    &chat_id.to_string(),
                                    &reply,
                                )
                                .await
                                {
                                    println!("[gateway] Telegram send failed: {}", scrub_telegram_error(&e, &token));
                                }
                            }
                            if changed {
                                save_offset(offset);
                            }
                        }
                        Err(e) => println!(
                            "[gateway] Telegram parse error: {}",
                            scrub_telegram_error(&e, &token)
                        ),
                    }
                }
            }
            Err(e) => println!(
                "[gateway] Telegram poll failed: {}",
                scrub_telegram_error(&e.without_url().to_string(), &token)
            ),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Start the configured HTTP/Telegram gateway until Ctrl-C.
pub async fn run(cfg: Config) -> Result<()> {
    let state = GatewayState::new(cfg.clone())?;
    if state.token.is_none() {
        println!(
            "gateway: warning: env {} is not set; POST /message will be unavailable",
            cfg.gateway.token_env
        );
    }
    let mut handles = Vec::new();
    if !cfg.gateway.listen.trim().is_empty() {
        let addr: SocketAddr = cfg.gateway.listen.trim().parse()?;
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| anyhow!("cannot listen on {addr}: {e}"))?;
        println!("gateway: HTTP listening on http://{}", listener.local_addr()?);
        let state = state.clone();
        handles.push(tokio::spawn(serve_http(listener, state)));
    }
    if !cfg.gateway.telegram_allowed_chat_ids.is_empty() {
        let env_name = cfg.gateway.telegram_bot_token_env.trim();
        match std::env::var(env_name).ok().filter(|v| !v.trim().is_empty()) {
            Some(token) => {
                redact::register_secret(&token);
                println!(
                    "gateway: Telegram polling enabled ({} allowed chat(s))",
                    cfg.gateway.telegram_allowed_chat_ids.len()
                );
                let state = state.clone();
                let poll = cfg.gateway.telegram_poll_secs;
                handles.push(tokio::spawn(telegram_loop(state, token, poll)));
            }
            None => println!(
                "gateway: Telegram polling disabled: env {env_name} is not set"
            ),
        }
    }
    println!("gateway running; press Ctrl-C to stop");
    tokio::signal::ctrl_c().await?;
    for h in handles {
        h.abort();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_head_parsing_and_bearer_auth() {
        let (m, p, h) = parse_request_head(
            "POST /message HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret\r\nContent-Length: 2",
        )
        .unwrap();
        assert_eq!(m, "POST");
        assert_eq!(p, "/message");
        let req = HttpRequest { method: m, path: p, headers: h, body: Vec::new() };
        assert_eq!(bearer_token(&req), Some("secret"));
        assert!(ct_eq("secret", "secret"));
        assert!(!ct_eq("secret", "secre"));
        assert!(!ct_eq("secret", "secreu"));
        let (m, p, _) = parse_request_head("GET /health HTTP/1.1").unwrap();
        assert_eq!((m.as_str(), p.as_str()), ("GET", "/health"));
        assert!(parse_request_head("nonsense").is_err());
    }

    #[test]
    fn telegram_updates_parse_and_filter() {
        let body = r#"{"ok":true,"result":[
            {"update_id":10,"message":{"chat":{"id":123},"text":"/start"}},
            {"update_id":11,"message":{"chat":{"id":456},"text":"do work"}},
            {"update_id":12,"edited_message":{"chat":{"id":123},"text":"ignored"}}
        ]}"#;
        let updates = parse_telegram_updates(body).unwrap();
        assert_eq!(updates, vec![(10, 123, "/start".into()), (11, 456, "do work".into())]);
        assert!(parse_telegram_updates(r#"{"ok":false,"description":"bad token"}"#).is_err());
    }
}
