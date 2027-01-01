use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::Path;

use crate::policy::Mode;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub llm: LlmConfig,
    pub agent: AgentConfig,
    /// Name of the profile used by default; "local" is implicit from `[llm]`.
    #[serde(default = "default_profile")]
    pub default_profile: String,
    #[serde(default)]
    pub profiles: Vec<ProfileConfig>,
    #[serde(default)]
    pub escalation: EscalationConfig,
    /// Optional MCP servers; disabled or failed servers never block startup.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    pub web: WebConfig,
    #[serde(default)]
    pub agents: AgentsConfig,
    #[serde(default)]
    pub delivery: DeliveryConfig,
    #[serde(default)]
    pub gateway: GatewayConfig,
    #[serde(default)]
    pub jobs: Vec<JobConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    /// Rough cap on the conversation sent to the model, in characters
    /// (about 4 characters per token). Oldest whole turns are dropped to fit.
    #[serde(default = "default_history_budget")]
    pub history_budget_chars: usize,
    /// Hard cap on tokens generated per model call.
    #[serde(default = "default_max_response_tokens")]
    pub max_response_tokens: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    pub workspace: String,
    pub allowed_commands: Vec<String>,
    #[serde(default)]
    pub extra_instructions: String,
    /// plan | ask | auto-edit | auto
    #[serde(default = "default_mode")]
    pub mode: String,
    /// Command prefixes that never need approval, e.g. "cargo test".
    #[serde(default = "default_auto_commands")]
    pub auto_approve_commands: Vec<String>,
    /// If the model replies with code but calls no tool, send one short nudge.
    #[serde(default = "default_nudge")]
    pub nudge_on_no_tools: bool,
    /// Run chat/run in an isolated git worktree under ~/.agent-sandbox/.
    #[serde(default)]
    pub isolate: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JobConfig {
    pub name: String,
    pub cron: String,
    pub prompt: String,
    pub workspace: Option<String>,
    /// Scheduled runs are unattended, so they cannot ask for approval.
    /// Defaults to "plan" (read-only, plus trusted test/check commands).
    pub mode: Option<String>,
    /// Allow this unattended job to use the configured escalation profile.
    #[serde(default)]
    pub allow_escalation: bool,
    /// Where to send the finished result: any of `telegram`, `email`.
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub deliver: Vec<String>,
}

fn de_string_or_vec<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    use serde::de::Error;
    let v = serde_json::Value::deserialize(d).map_err(D::Error::custom)?;
    match v {
        serde_json::Value::Null => Ok(Vec::new()),
        serde_json::Value::String(s) => Ok(s
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()),
        serde_json::Value::Array(items) => items
            .into_iter()
            .map(|x| match x {
                serde_json::Value::String(s) => Ok(s.trim().to_string()),
                other => Err(D::Error::custom(format!("deliver entries must be strings, got {other}"))),
            })
            .collect(),
        other => Err(D::Error::custom(format!(
            "deliver must be a string or array of strings, got {other}"
        ))),
    }
}

/// Global delivery credentials for scheduled job notifications.
#[derive(Debug, Clone, Deserialize)]
pub struct DeliveryConfig {
    /// Environment variable holding the Telegram bot token.
    #[serde(default = "default_telegram_token_env")]
    pub telegram_bot_token_env: String,
    /// Destination chat id for scheduled Telegram messages.
    #[serde(default)]
    pub telegram_chat_id: String,
    /// Telegram Bot API base URL (override for tests or local proxies).
    #[serde(default = "default_telegram_api_base")]
    pub telegram_api_base: String,
    /// Sender address for email delivery.
    #[serde(default)]
    pub email_from: String,
    /// Recipient address for email delivery.
    #[serde(default)]
    pub email_to: String,
    /// Environment variable holding the SMTP URL: smtp://host:587 or smtps://user:pass@host:465.
    #[serde(default = "default_smtp_url_env")]
    pub smtp_url_env: String,
}

impl Default for DeliveryConfig {
    fn default() -> Self {
        Self {
            telegram_bot_token_env: default_telegram_token_env(),
            telegram_chat_id: String::new(),
            telegram_api_base: default_telegram_api_base(),
            email_from: String::new(),
            email_to: String::new(),
            smtp_url_env: default_smtp_url_env(),
        }
    }
}

/// Phone/messaging gateway settings.
#[derive(Debug, Clone, Deserialize)]
pub struct GatewayConfig {
    /// HTTP listen address; empty disables the HTTP endpoint.
    #[serde(default = "default_gateway_listen")]
    pub listen: String,
    /// Environment variable holding the bearer token for POST /message.
    #[serde(default = "default_gateway_token_env")]
    pub token_env: String,
    /// Unattended mode for gateway messages: plan, ask, auto-edit or auto.
    #[serde(default = "default_gateway_mode")]
    pub mode: String,
    /// Optional initial model profile for gateway runs.
    #[serde(default)]
    pub profile: Option<String>,
    /// Allow gateway runs to use the configured escalation profile.
    #[serde(default)]
    pub allow_escalation: bool,
    /// Environment variable holding the Telegram bot token for long polling.
    #[serde(default = "default_telegram_token_env")]
    pub telegram_bot_token_env: String,
    /// Telegram chat ids allowed to message the agent (empty disables Telegram).
    #[serde(default)]
    pub telegram_allowed_chat_ids: Vec<String>,
    #[serde(default = "default_telegram_api_base")]
    pub telegram_api_base: String,
    /// Long-poll timeout in seconds for Telegram getUpdates.
    #[serde(default = "default_gateway_poll_secs")]
    pub telegram_poll_secs: u64,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            listen: default_gateway_listen(),
            token_env: default_gateway_token_env(),
            mode: default_gateway_mode(),
            profile: None,
            allow_escalation: false,
            telegram_bot_token_env: default_telegram_token_env(),
            telegram_allowed_chat_ids: Vec::new(),
            telegram_api_base: default_telegram_api_base(),
            telegram_poll_secs: default_gateway_poll_secs(),
        }
    }
}

/// One additional model profile. `[llm]` remains the implicit `local` profile.
#[derive(Debug, Clone, Deserialize)]
pub struct ProfileConfig {
    pub name: String,
    pub base_url: String,
    /// Name of the environment variable holding the API key (never the key itself).
    #[serde(default)]
    pub api_key_env: Option<String>,
    pub model: String,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub max_turns: Option<usize>,
    #[serde(default)]
    pub history_budget_chars: Option<usize>,
    /// Remote profiles may send data off the machine and need explicit approval.
    #[serde(default)]
    pub remote: bool,
}

/// One MCP server to connect to at startup.
#[derive(Debug, Clone, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    /// stdio | http
    #[serde(default = "default_mcp_transport")]
    pub transport: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables for a stdio server.
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub url: Option<String>,
    /// HTTP header name -> environment variable holding its value.
    #[serde(default)]
    pub headers_env: std::collections::BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_mcp_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub allow_tools: Vec<String>,
    #[serde(default)]
    pub deny_tools: Vec<String>,
    #[serde(default = "default_mcp_max_tools")]
    pub max_tools: usize,
    /// ask | read_only | trusted
    #[serde(default = "default_mcp_trust")]
    pub trust: String,
}

fn default_mcp_transport() -> String { "stdio".into() }
fn default_mcp_timeout() -> u64 { 30 }
fn default_mcp_max_tools() -> usize { 20 }
fn default_mcp_trust() -> String { "ask".into() }
fn default_true() -> bool { true }

/// `web_fetch` policy and limits.
#[derive(Debug, Clone, Deserialize)]
pub struct WebConfig {
    /// Hosts that may be fetched without prompting (exact or `*.example.com`).
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub allow_localhost: bool,
    #[serde(default = "default_web_max_redirects")]
    pub max_redirects: usize,
    #[serde(default = "default_web_timeout")]
    pub timeout_secs: u64,
}
impl Default for WebConfig {
    fn default() -> Self {
        Self {
            allow: Vec::new(),
            allow_localhost: false,
            max_redirects: default_web_max_redirects(),
            timeout_secs: default_web_timeout(),
        }
    }
}
fn default_web_max_redirects() -> usize { 3 }
fn default_web_timeout() -> u64 { 15 }

/// Settings for read-only `delegate` subagents.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct AgentsConfig {
    /// Profile used by subagents; defaults to the active profile.
    #[serde(default)]
    pub subagent_profile: Option<String>,
}

/// Optional automatic escalation to another (usually remote) profile.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct EscalationConfig {
    /// Profile to switch to; must be a remote profile when set.
    #[serde(default)]
    pub profile: Option<String>,
    /// Any of: loop_guard, tool_errors, max_turns, manual.
    #[serde(default)]
    pub triggers: Vec<String>,
}

impl EscalationConfig {
    pub fn has_trigger(&self, trigger: &str) -> bool {
        self.triggers.iter().any(|t| t.eq_ignore_ascii_case(trigger))
    }

    pub fn is_enabled(&self) -> bool {
        self.profile.as_deref().is_some_and(|p| !p.is_empty()) && !self.triggers.is_empty()
    }
}

fn default_telegram_token_env() -> String {
    "TELEGRAM_BOT_TOKEN".into()
}
fn default_smtp_url_env() -> String {
    "NORBS_SMTP_URL".into()
}
fn default_telegram_api_base() -> String {
    "https://api.telegram.org".into()
}
fn default_gateway_listen() -> String {
    "127.0.0.1:8787".into()
}
fn default_gateway_token_env() -> String {
    "NORBS_GATEWAY_TOKEN".into()
}
fn default_gateway_mode() -> String {
    "plan".into()
}
fn default_gateway_poll_secs() -> u64 {
    25
}

fn default_profile() -> String {
    "local".into()
}
fn default_temperature() -> f64 {
    0.2
}
fn default_max_turns() -> usize {
    8
}
fn default_history_budget() -> usize {
    24_000
}
fn default_max_response_tokens() -> u64 {
    2048
}
fn default_mode() -> String {
    "ask".into()
}
fn default_nudge() -> bool {
    true
}
fn default_auto_commands() -> Vec<String> {
    [
        "ls",
        "cat",
        "grep",
        "pytest",
        "python3 -m unittest",
        "python3 -m pytest",
        "cargo test",
        "cargo check",
        "cargo clippy",
        "npm test",
        "npm run test",
        "pnpm test",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Expand a leading `~` to the user's home directory. Other `~user` forms are
/// left alone; paths without a leading `~` are returned unchanged.
pub fn expand_tilde(path: &str) -> String {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    expand_tilde_with_home(path, home.as_deref())
}

fn expand_tilde_with_home(path: &str, home: Option<&Path>) -> String {
    let Some(home) = home else { return path.to_string() };
    if path == "~" {
        return home.to_string_lossy().into_owned();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return home.join(rest).to_string_lossy().into_owned();
    }
    path.to_string()
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config file {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text)
            .with_context(|| format!("invalid config in {}", path.display()))?;
        cfg.agent.workspace = expand_tilde(&cfg.agent.workspace);
        for job in &mut cfg.jobs {
            if let Some(ws) = &job.workspace {
                job.workspace = Some(expand_tilde(ws));
            }
        }
        cfg.validate()?;
        for warning in crate::profile::warnings(&cfg) {
            eprintln!("warning: {warning}");
        }
        let _ = crate::profile::resolve_profiles(&cfg);
        for m in &cfg.mcp_servers {
            for value in m.env.values() {
                crate::redact::register_secret(value);
            }
            for env_name in m.headers_env.values() {
                if let Ok(value) = std::env::var(env_name) {
                    crate::redact::register_secret(&value);
                }
            }
        }
        for env_name in [
            &cfg.delivery.telegram_bot_token_env,
            &cfg.delivery.smtp_url_env,
            &cfg.gateway.token_env,
            &cfg.gateway.telegram_bot_token_env,
        ] {
            let env_name = env_name.trim();
            if !env_name.is_empty() {
                if let Ok(value) = std::env::var(env_name) {
                    crate::redact::register_secret(&value);
                }
            }
        }
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        if self.llm.max_response_tokens == 0 {
            bail!("[llm] max_response_tokens must be greater than 0");
        }
        if self.default_profile.trim().is_empty() {
            bail!("default_profile must not be empty");
        }
        let mut names: Vec<String> = vec!["local".to_string()];
        for p in &self.profiles {
            if p.name.trim().is_empty() {
                bail!("profile name must not be empty");
            }
            if p.name != p.name.trim() || p.name.chars().any(|c| c.is_whitespace()) {
                bail!("profile name '{}' must not contain whitespace", p.name);
            }
            if p.model.trim().is_empty() {
                bail!("profile '{}' model must not be empty", p.name);
            }
            if p.base_url.trim().is_empty() {
                bail!("profile '{}' base_url must not be empty", p.name);
            }
            if p.max_turns == Some(0) {
                bail!("profile '{}' max_turns must be greater than 0", p.name);
            }
            if p.history_budget_chars == Some(0) {
                bail!("profile '{}' history_budget_chars must be greater than 0", p.name);
            }
            if names.contains(&p.name) {
                bail!("duplicate profile name '{}'", p.name);
            }
            names.push(p.name.clone());
        }
        if !names.contains(&self.default_profile) {
            bail!(
                "default_profile '{}' is not defined (available: {})",
                self.default_profile,
                names.join(", ")
            );
        }
        if let Some(escalation_profile) = &self.escalation.profile {
            let escalation_profile = escalation_profile.trim();
            if !self.escalation.triggers.is_empty() || !escalation_profile.is_empty() {
                if escalation_profile.is_empty() {
                    bail!("[escalation] profile must not be empty when triggers are set");
                }
                if !names.iter().any(|n| n == escalation_profile) {
                    bail!("[escalation] profile '{escalation_profile}' is not defined");
                }
                let mut seen = std::collections::HashSet::new();
                for trigger in &self.escalation.triggers {
                    let t = trigger.to_ascii_lowercase();
                    if !matches!(t.as_str(), "loop_guard" | "tool_errors" | "max_turns" | "manual") {
                        bail!(
                            "[escalation] unknown trigger '{trigger}'; choose loop_guard, tool_errors, max_turns, manual"
                        );
                    }
                    if !seen.insert(t) {
                        bail!("[escalation] duplicate trigger '{trigger}'");
                    }
                }
                let p = self
                    .profiles
                    .iter()
                    .find(|p| p.name == escalation_profile)
                    .expect("validated above");
                if !p.remote {
                    bail!("[escalation] profile '{escalation_profile}' must set remote = true");
                }
            }
        }
        if let Some(p) = &self.agents.subagent_profile {
            let p = p.trim();
            if p.is_empty() || !names.iter().any(|n| n == p) {
                bail!("[agents] subagent_profile '{}' is not defined", p);
            }
        }
        if self.web.max_redirects > 10 {
            bail!("[web] max_redirects must be at most 10");
        }
        if self.web.timeout_secs == 0 {
            bail!("[web] timeout_secs must be greater than 0");
        }
        for host in &self.web.allow {
            let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
            let bare = h.strip_prefix("*.").unwrap_or(&h);
            if h.is_empty()
                || bare.is_empty()
                || bare.contains('*')
                || h.contains('/')
                || h.contains(':')
                || h.chars().any(char::is_whitespace)
            {
                bail!("[web] allow entry '{host}' must be a hostname or *.hostname");
            }
        }
        let mut mcp_names = std::collections::HashSet::new();
        for m in &self.mcp_servers {
            if m.name.trim().is_empty() {
                bail!("MCP server name must not be empty");
            }
            if m.name != m.name.trim() || m.name.chars().any(|c| c.is_whitespace()) {
                bail!("MCP server name '{}' must not contain whitespace", m.name);
            }
            if !mcp_names.insert(m.name.as_str()) {
                bail!("duplicate MCP server name '{}'", m.name);
            }
            match m.transport.trim().to_ascii_lowercase().as_str() {
                "stdio" => {
                    if m.command.as_deref().map(str::trim).unwrap_or("").is_empty() {
                        bail!("MCP server '{}': stdio transport requires command", m.name);
                    }
                }
                "http" => {
                    let url = m.url.as_deref().map(str::trim).unwrap_or("");
                    if url.is_empty() {
                        bail!("MCP server '{}': http transport requires url", m.name);
                    }
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        bail!("MCP server '{}': url must start with http:// or https://", m.name);
                    }
                }
                other => bail!(
                    "MCP server '{}': unknown transport '{}' (choose stdio or http)",
                    m.name, other
                ),
            }
            if m.timeout_secs == 0 {
                bail!("MCP server '{}': timeout_secs must be greater than 0", m.name);
            }
            if m.max_tools == 0 {
                bail!("MCP server '{}': max_tools must be greater than 0", m.name);
            }
            if let Err(e) = m.trust.parse::<crate::policy::McpTrust>() {
                bail!("MCP server '{}': {e}", m.name);
            }
            for pattern in m.allow_tools.iter().chain(m.deny_tools.iter()) {
                globset::Glob::new(pattern)
                    .map_err(|e| anyhow::anyhow!("MCP server '{}': invalid tool glob '{pattern}': {e}", m.name))?;
            }
        }
        if let Err(e) = self.agent.mode.parse::<Mode>() {
            bail!("[agent] mode: {e}");
        }
        if !self.delivery.telegram_api_base.trim().is_empty() {
            let base = self.delivery.telegram_api_base.trim();
            if !(base.starts_with("http://") || base.starts_with("https://")) {
                bail!("[delivery] telegram_api_base must start with http:// or https://");
            }
        }
        if self.delivery.telegram_bot_token_env.trim().is_empty() {
            bail!("[delivery] telegram_bot_token_env must not be empty");
        }
        if self.delivery.smtp_url_env.trim().is_empty() {
            bail!("[delivery] smtp_url_env must not be empty");
        }
        for (field, value) in [
            ("email_from", &self.delivery.email_from),
            ("email_to", &self.delivery.email_to),
            ("telegram_chat_id", &self.delivery.telegram_chat_id),
        ] {
            if value.contains(['\r', '\n']) {
                bail!("[delivery] {field} must be a single line");
            }
        }
        let mut job_names = std::collections::HashSet::new();
        for job in &self.jobs {
            if job.name.trim().is_empty() {
                bail!("job name must not be empty");
            }
            if !job_names.insert(job.name.as_str()) {
                bail!("duplicate job name '{}'", job.name);
            }
            if job.cron.trim().is_empty() {
                bail!("job '{}': cron must not be empty", job.name);
            }
            let mut seen_channels = std::collections::HashSet::new();
            for channel in &job.deliver {
                let ch = channel.trim().to_ascii_lowercase();
                if !seen_channels.insert(ch.clone()) {
                    bail!("job '{}': duplicate delivery channel '{}'", job.name, channel);
                }
                match ch.as_str() {
                    "telegram" => {
                        if self.delivery.telegram_chat_id.trim().is_empty() {
                            bail!(
                                "job '{}': telegram delivery requires [delivery] telegram_chat_id",
                                job.name
                            );
                        }
                        if self.delivery.telegram_bot_token_env.trim().is_empty() {
                            bail!(
                                "job '{}': telegram delivery requires [delivery] telegram_bot_token_env",
                                job.name
                            );
                        }
                    }
                    "email" => {
                        if self.delivery.email_from.trim().is_empty()
                            || self.delivery.email_to.trim().is_empty()
                        {
                            bail!(
                                "job '{}': email delivery requires [delivery] email_from and email_to",
                                job.name
                            );
                        }
                        if self.delivery.smtp_url_env.trim().is_empty() {
                            bail!(
                                "job '{}': email delivery requires [delivery] smtp_url_env",
                                job.name
                            );
                        }
                    }
                    other => bail!(
                        "job '{}': unknown delivery channel '{}'; use telegram or email",
                        job.name,
                        other
                    ),
                }
            }
            if let Some(m) = &job.mode {
                if let Err(e) = m.parse::<Mode>() {
                    bail!("job '{}' mode: {e}", job.name);
                }
            }
        }
        let gw = &self.gateway;
        if let Err(e) = gw.mode.parse::<Mode>() {
            bail!("[gateway] mode: {e}");
        }
        if let Some(profile) = &gw.profile {
            let p = profile.trim();
            if p.is_empty() || !names.iter().any(|n| n == p) {
                bail!("[gateway] profile '{}' is not defined", p);
            }
        }
        if gw.listen.trim().is_empty() && gw.telegram_allowed_chat_ids.is_empty() {
            bail!("[gateway] configure listen and/or telegram_allowed_chat_ids");
        }
        if !gw.listen.trim().is_empty() {
            if let Err(e) = gw.listen.trim().parse::<std::net::SocketAddr>() {
                bail!("[gateway] listen '{}' must be a socket address like 127.0.0.1:8787: {e}", gw.listen);
            }
        }
        if gw.token_env.trim().is_empty() {
            bail!("[gateway] token_env must not be empty");
        }
        if gw.telegram_bot_token_env.trim().is_empty() {
            bail!("[gateway] telegram_bot_token_env must not be empty");
        }
        let api_base = gw.telegram_api_base.trim();
        if !api_base.is_empty() && !(api_base.starts_with("http://") || api_base.starts_with("https://")) {
            bail!("[gateway] telegram_api_base must start with http:// or https://");
        }
        if gw.telegram_poll_secs == 0 || gw.telegram_poll_secs > 300 {
            bail!("[gateway] telegram_poll_secs must be between 1 and 300");
        }
        let mut seen_chats = std::collections::HashSet::new();
        for id in &gw.telegram_allowed_chat_ids {
            let t = id.trim();
            if t.is_empty() || t.parse::<i64>().is_err() || t == "0" {
                bail!("[gateway] telegram_allowed_chat_ids entries must be non-zero integers");
            }
            if !seen_chats.insert(t.to_string()) {
                bail!("[gateway] duplicate telegram chat id '{}'", id);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_config_parses_and_validates() {
        let cfg: Config = toml::from_str(include_str!("../config.toml")).expect("config.toml must parse");
        cfg.validate().expect("config.toml must validate");
        assert!(cfg.agent.auto_approve_commands.contains(&"cargo test".to_string()));
        assert_eq!(cfg.jobs[0].mode.as_deref(), Some("plan"));
    }

    #[test]
    fn tilde_expands_only_home_prefix() {
        let home = Path::new("/home/tester");
        assert_eq!(expand_tilde_with_home("~/Projects/", Some(home)), "/home/tester/Projects/");
        assert_eq!(expand_tilde_with_home("~", Some(home)), "/home/tester");
        assert_eq!(expand_tilde_with_home("~other/x", Some(home)), "~other/x");
        assert_eq!(expand_tilde_with_home("./x", Some(home)), "./x");
        assert_eq!(expand_tilde_with_home("~/x", None), "~/x");
    }

    #[test]
    fn minimal_config_gets_safe_defaults() {
        let cfg: Config = toml::from_str(
            r#"
            [llm]
            base_url = "http://x/v1"
            api_key = "k"
            model = "m"
            [agent]
            workspace = "."
            allowed_commands = ["ls"]
            "#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.agent.mode, "ask", "the default mode must be the safe one");
        assert!(cfg.agent.nudge_on_no_tools, "nudge is on by default");
        assert!(!cfg.agent.isolate, "isolation is off by default");
        assert_eq!(cfg.llm.history_budget_chars, 24_000);
        assert_eq!(cfg.llm.max_response_tokens, 2048);
        assert!(cfg.jobs.is_empty());
    }

    #[test]
    fn zero_max_response_tokens_is_rejected() {
        let cfg: Config = toml::from_str(
            r#"
            [llm]
            base_url = "http://x/v1"
            api_key = "k"
            model = "m"
            max_response_tokens = 0
            [agent]
            workspace = "."
            allowed_commands = []
            "#,
        )
        .unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("max_response_tokens"));
    }

    #[test]
    fn invalid_mode_is_rejected() {
        let cfg: Config = toml::from_str(
            r#"
            [llm]
            base_url = "http://x/v1"
            api_key = "k"
            model = "m"
            [agent]
            workspace = "."
            allowed_commands = []
            mode = "yolo"
            "#,
        )
        .unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("unknown mode"));
    }

    #[test]
    fn delivery_and_gateway_config_validation() {
        let base = r#"
            [llm]
            base_url = "http://x/v1"
            api_key = "k"
            model = "m"
            [agent]
            workspace = "."
            allowed_commands = []
            [delivery]
            telegram_chat_id = "123"
            email_from = "a@example.com"
            email_to = "b@example.com"
            [gateway]
            mode = "plan"
            telegram_allowed_chat_ids = ["123"]
            [[jobs]]
            name = "j"
            cron = "0 0 2 * * *"
            prompt = "p"
        "#;
        let cfg: Config = toml::from_str(&(base.to_string() + "deliver = \"telegram\"\n")) .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.jobs[0].deliver, vec!["telegram".to_string()]);
        assert_eq!(cfg.gateway.listen, "127.0.0.1:8787");

        let cfg: Config = toml::from_str(&(base.to_string() + "deliver = [\"telegram\", \"email\"]\n")).unwrap();
        cfg.validate().unwrap();

        let bad: Config = toml::from_str(&(base.to_string() + "deliver = [\"slack\"]\n")).unwrap();
        assert!(bad.validate().unwrap_err().to_string().contains("unknown delivery channel"));
    }
}
