//! Model profiles, selection state and the pure escalation decision function.

use crate::{
    config::{Config, EscalationConfig, ProfileConfig},
    redact,
};
use anyhow::{bail, Result};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Mutex, RwLock,
};

/// A fully resolved profile (secrets loaded from the environment at build/load time).
#[derive(Clone, Debug)]
pub struct ResolvedProfile {
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub temperature: f64,
    pub max_turns: usize,
    pub history_budget_chars: usize,
    pub remote: bool,
}

/// Runtime signals that can trigger escalation on the next model call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelSignals {
    pub loop_guard: bool,
    pub consecutive_tool_errors: usize,
    pub turn: usize,
    pub max_turns: usize,
    pub manual: bool,
}

/// Shared state for the active profile, live signals and per-session approval.
pub struct ModelState {
    profiles: Vec<ResolvedProfile>,
    escalation: EscalationConfig,
    active: RwLock<String>,
    signals: Mutex<ModelSignals>,
    approved_escalation: AtomicBool,
    declined_escalation: AtomicBool,
    turn: AtomicUsize,
    session: Mutex<Option<String>>,
}

impl ModelState {
    pub fn new(cfg: &Config, initial: Option<&str>) -> Result<Self> {
        let profiles = resolve_profiles(cfg);
        let initial = initial.unwrap_or(&cfg.default_profile);
        if !profiles.iter().any(|p| p.name == initial) {
            bail!("unknown profile '{initial}'");
        }
        Ok(Self {
            profiles,
            escalation: cfg.escalation.clone(),
            active: RwLock::new(initial.to_string()),
            signals: Mutex::new(ModelSignals::default()),
            approved_escalation: AtomicBool::new(false),
            declined_escalation: AtomicBool::new(false),
            turn: AtomicUsize::new(0),
            session: Mutex::new(None),
        })
    }

    pub fn profiles(&self) -> &[ResolvedProfile] {
        &self.profiles
    }

    pub fn profile(&self, name: &str) -> Option<ResolvedProfile> {
        self.profiles.iter().find(|p| p.name == name).cloned()
    }

    pub fn active_name(&self) -> String {
        self.active.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn active_profile(&self) -> ResolvedProfile {
        let name = self.active_name();
        self.profile(&name).unwrap_or_else(|| self.profiles[0].clone())
    }

    pub fn set_active(&self, name: &str) -> Result<()> {
        if !self.profiles.iter().any(|p| p.name == name) {
            bail!("unknown profile '{name}'");
        }
        *self.active.write().unwrap_or_else(|e| e.into_inner()) = name.to_string();
        self.turn.store(0, Ordering::Relaxed);
        *self.signals.lock().unwrap_or_else(|e| e.into_inner()) = ModelSignals::default();
        Ok(())
    }

    pub fn next_turn(&self) -> usize {
        self.turn.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Reset per-run loop/error/turn signals (but keep the active profile and
    /// any prior escalation approval/decline decision).
    pub fn reset_run_signals(&self) {
        self.turn.store(0, Ordering::Relaxed);
        *self.signals.lock().unwrap_or_else(|e| e.into_inner()) = ModelSignals::default();
    }

    pub fn signals(&self) -> ModelSignals {
        self.signals.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_tool_errors(&self, errors: usize) {
        self.signals.lock().unwrap_or_else(|e| e.into_inner()).consecutive_tool_errors = errors;
    }

    pub fn set_loop_guard(&self, hit: bool) {
        self.signals.lock().unwrap_or_else(|e| e.into_inner()).loop_guard = hit;
    }

    pub fn set_session(&self, id: &str) {
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.to_string());
    }

    pub fn session(&self) -> Option<String> {
        self.session.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn escalation(&self) -> &EscalationConfig {
        &self.escalation
    }

    pub fn escalation_approved(&self) -> bool {
        self.approved_escalation.load(Ordering::Relaxed)
    }

    pub fn mark_escalation_approved(&self) {
        self.approved_escalation.store(true, Ordering::Relaxed);
    }

    pub fn escalation_declined(&self) -> bool {
        self.declined_escalation.load(Ordering::Relaxed)
    }

    pub fn mark_escalation_declined(&self) {
        self.declined_escalation.store(true, Ordering::Relaxed);
    }
}

/// Build resolved profiles: the implicit `local` profile from `[llm]`, then each
/// `[[profiles]]` entry. `api_key_env` values are read from the environment and
/// registered for redaction; a missing value returns an empty key and is reported
/// by [`warnings`] rather than failing.
pub fn resolve_profiles(cfg: &Config) -> Vec<ResolvedProfile> {
    let mut out = vec![ResolvedProfile {
        name: "local".into(),
        base_url: cfg.llm.base_url.clone(),
        api_key: cfg.llm.api_key.clone(),
        model: cfg.llm.model.clone(),
        temperature: cfg.llm.temperature,
        max_turns: cfg.llm.max_turns,
        history_budget_chars: cfg.llm.history_budget_chars,
        remote: false,
    }];
    for p in &cfg.profiles {
        out.push(resolve_one(cfg, p));
    }
    redact::register_secret(&cfg.llm.api_key);
    for p in &out {
        redact::register_secret(&p.api_key);
    }
    out
}

fn resolve_one(cfg: &Config, p: &ProfileConfig) -> ResolvedProfile {
    let api_key = match p.api_key_env.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(env_name) => std::env::var(env_name).unwrap_or_default(),
        None if p.remote => String::new(),
        None => cfg.llm.api_key.clone(),
    };
    ResolvedProfile {
        name: p.name.clone(),
        base_url: p.base_url.clone(),
        api_key,
        model: p.model.clone(),
        temperature: p.temperature.unwrap_or(cfg.llm.temperature),
        max_turns: p.max_turns.unwrap_or(cfg.llm.max_turns),
        history_budget_chars: p.history_budget_chars.unwrap_or(cfg.llm.history_budget_chars),
        remote: p.remote,
    }
}

/// Human-readable warnings about profile environment variables (never secrets).
pub fn warnings(cfg: &Config) -> Vec<String> {
    let mut out = Vec::new();
    for p in &cfg.profiles {
        if p.remote {
            match p.api_key_env.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(env_name) => {
                    if std::env::var(env_name).map(|v| v.trim().is_empty()).unwrap_or(true) {
                        out.push(format!(
                            "profile '{}' is remote but environment variable '{env_name}' is not set; requests may fail",
                            p.name
                        ));
                    }
                }
                None => out.push(format!(
                    "profile '{}' is remote but has no api_key_env configured; requests may fail",
                    p.name
                )),
            }
        }
    }
    out
}

/// Pure escalation decision: given current state and signals, return the profile
/// name to switch to, or `None`. Kept free of I/O and locks so it is easy to test.
pub fn choose_model(state: &ModelState, signals: &ModelSignals) -> Option<String> {
    if state.escalation_declined() {
        return None;
    }
    let esc = &state.escalation;
    if !esc.is_enabled() {
        return None;
    }
    let target = esc.profile.as_deref()?.trim();
    if target.is_empty() || target == state.active_name() {
        return None;
    }
    let triggered = (signals.loop_guard && esc.has_trigger("loop_guard"))
        || (signals.consecutive_tool_errors >= 3 && esc.has_trigger("tool_errors"))
        || (signals.turn >= signals.max_turns && signals.max_turns > 0 && esc.has_trigger("max_turns"))
        || (signals.manual && esc.has_trigger("manual"));
    if triggered {
        Some(target.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_escalation(triggers: &[&str]) -> Config {
        let trigger_list = triggers
            .iter()
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(", ");
        toml::from_str(&format!(
            r#"
            default_profile = "local"
            [llm]
            base_url = "http://127.0.0.1:1/v1"
            api_key = "k"
            model = "local-model"
            [agent]
            workspace = "."
            allowed_commands = []

            [[profiles]]
            name = "remote"
            base_url = "http://127.0.0.1:2/v1"
            api_key_env = "NORBS_TEST_MISSING_KEY"
            model = "big-model"
            remote = true

            [escalation]
            profile = "remote"
            triggers = [{trigger_list}]
            "#,
        ))
        .unwrap()
    }

    #[test]
    fn resolves_implicit_local_and_remote_profile() {
        let cfg = cfg_with_escalation(&[]);
        let ps = resolve_profiles(&cfg);
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0].name, "local");
        assert_eq!(ps[0].model, "local-model");
        assert_eq!(ps[1].name, "remote");
        assert!(ps[1].remote);
        assert_eq!(ps[1].max_turns, cfg.llm.max_turns);
    }

    #[test]
    fn choose_model_requires_configured_trigger_and_target() {
        let cfg = cfg_with_escalation(&["loop_guard", "tool_errors", "max_turns", "manual"]);
        let state = ModelState::new(&cfg, Some("local")).unwrap();
        let mut s = ModelSignals { max_turns: 8, ..Default::default() };
        assert_eq!(choose_model(&state, &s), None);
        s.consecutive_tool_errors = 3;
        assert_eq!(choose_model(&state, &s).as_deref(), Some("remote"));
        s.consecutive_tool_errors = 0;
        s.turn = 8;
        assert_eq!(choose_model(&state, &s).as_deref(), Some("remote"));
        s.turn = 0;
        s.manual = true;
        assert_eq!(choose_model(&state, &s).as_deref(), Some("remote"));
        s.manual = false;
        s.loop_guard = true;
        assert_eq!(choose_model(&state, &s).as_deref(), Some("remote"));

        let cfg2 = cfg_with_escalation(&["manual"]);
        let state2 = ModelState::new(&cfg2, Some("local")).unwrap();
        let mut s2 = ModelSignals { loop_guard: true, consecutive_tool_errors: 99, turn: 99, max_turns: 8, manual: false };
        assert_eq!(choose_model(&state2, &s2), None);
        s2.manual = true;
        assert_eq!(choose_model(&state2, &s2).as_deref(), Some("remote"));
    }

    #[test]
    fn already_on_escalation_profile_is_not_reselected() {
        let cfg = cfg_with_escalation(&["manual"]);
        let state = ModelState::new(&cfg, Some("remote")).unwrap();
        let s = ModelSignals { manual: true, ..Default::default() };
        assert_eq!(choose_model(&state, &s), None);
    }

    #[test]
    fn declined_escalation_is_remembered() {
        let cfg = cfg_with_escalation(&["manual"]);
        let state = ModelState::new(&cfg, Some("local")).unwrap();
        let s = ModelSignals { manual: true, ..Default::default() };
        assert!(choose_model(&state, &s).is_some());
        state.mark_escalation_declined();
        assert!(choose_model(&state, &s).is_none());
    }

    #[test]
    fn warnings_report_missing_remote_env_without_failing() {
        let cfg = cfg_with_escalation(&[]);
        let warnings = warnings(&cfg);
        assert!(warnings.iter().any(|w| w.contains("remote") && w.contains("NORBS_TEST_MISSING_KEY")));
    }
}
