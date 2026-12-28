//! Redaction of configured secret values and common authorization patterns.
//! Logging and session persistence call these helpers so a key or Bearer token
//! can never be written to disk or printed in an error.

use serde_json::Value;
use std::{
    collections::HashSet,
    sync::{OnceLock, RwLock},
};

const MASK: &str = "[REDACTED]";
static SECRETS: OnceLock<RwLock<HashSet<String>>> = OnceLock::new();

fn secrets() -> &'static RwLock<HashSet<String>> {
    SECRETS.get_or_init(|| RwLock::new(HashSet::new()))
}

/// Remember a secret value (and optionally its `sk-...` style fragments).
/// Very short values are ignored so unit-test dummy keys do not corrupt logs.
pub fn register_secret(value: &str) {
    let value = value.trim();
    if value.len() < 8 {
        return;
    }
    if let Ok(mut set) = secrets().write() {
        set.insert(value.to_string());
    }
}

fn bearer_patterns(s: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static AUTH: OnceLock<Regex> = OnceLock::new();
    static API_KEY: OnceLock<Regex> = OnceLock::new();
    let auth = AUTH.get_or_init(|| {
        Regex::new(r"(?i)(authorization\s*:\s*(?:bearer\s+)?|bearer\s+|x-api-key\s*:\s*)[A-Za-z0-9._~+/=-]{8,}").expect("valid auth regex")
    });
    let api_key = API_KEY.get_or_init(|| {
        Regex::new(r#"(?i)(api[_-]?key\s*[:=]\s*)[^\s,"']{8,}"#).expect("valid api key regex")
    });
    let out = auth.replace_all(s, "${1}[REDACTED]").into_owned();
    api_key.replace_all(&out, "${1}[REDACTED]").into_owned()
}
/// Scrub registered secrets and Authorization/Bearer/api-key patterns.
pub fn scrub_str(input: &str) -> String {
    let mut out = input.to_string();
    if let Ok(set) = secrets().read() {
        // Longest first so a key that contains another registered fragment is fully masked.
        let mut vals: Vec<&String> = set.iter().collect();
        vals.sort_by_key(|v| std::cmp::Reverse(v.len()));
        for secret in vals {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), MASK);
            }
        }
    }
    bearer_patterns(&out)
}

/// Recursively scrub strings (and values under secret-looking keys) in JSON.
pub fn scrub_json(value: &mut Value) {
    match value {
        Value::String(s) => *s = scrub_str(s),
        Value::Array(items) => {
            for item in items {
                scrub_json(item);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let lower = k.to_ascii_lowercase();
                if matches!(lower.as_str(), "authorization" | "api_key" | "apikey" | "token" | "password")
                    && v.is_string()
                {
                    *v = Value::String(MASK.into());
                } else {
                    scrub_json(v);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_registered_secret_and_patterns() {
        register_secret("super-secret-test-key-12345");
        assert_eq!(scrub_str("key=super-secret-test-key-12345"), "key=[REDACTED]");
        assert_eq!(scrub_str("Authorization: Bearer abcdefghijklmnop"), "Authorization: Bearer [REDACTED]");
        assert_eq!(scrub_str("bearer abcdefghijklmnop"), "bearer [REDACTED]");
        assert!(scrub_str("nothing secret here").contains("nothing secret"));
    }

    #[test]
    fn scrubs_json_recursively() {
        let mut v = serde_json::json!({"headers": {"Authorization": "Bearer abcdefghijkl"}, "msg": "token=supersecret"});
        register_secret("supersecret");
        scrub_json(&mut v);
        let s = v.to_string();
        assert!(!s.contains("abcdefghijkl"));
        assert!(s.contains("[REDACTED]"));
    }
}
