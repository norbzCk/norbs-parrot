//! The tools the agent can call. Every tool reports expected failures as
//! plain text (`Ok("ERROR: ...")`) so the model can read the problem and
//! correct itself, instead of the run aborting.

use serde::Deserialize;
use serde_json::Value;

pub mod delegate;
pub mod files;
pub mod git;
pub mod memory;
pub mod sandbox;
pub mod search;
pub mod shell;
pub mod todo;
pub mod web;

/// Lenient bool for small models: accepts true/false, "true"/"false", yes/no, 0/1.
pub fn de_bool<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    use serde::de::Error;
    match Value::deserialize(d)? {
        Value::Bool(b) => Ok(b),
        Value::Number(n) => match n.as_i64() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(D::Error::custom("expected true or false")),
        },
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" | "on" => Ok(true),
            "false" | "no" | "0" | "off" | "" => Ok(false),
            _ => Err(D::Error::custom(format!("expected true or false, got {s:?}"))),
        },
        Value::Null => Ok(false),
        other => Err(D::Error::custom(format!("expected true or false, got {other}"))),
    }
}

/// Lenient optional usize: accepts a number, numeric string, or null/empty.
pub fn de_opt_usize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
    use serde::de::Error;
    match Value::deserialize(d)? {
        Value::Null => Ok(None),
        Value::Number(n) => n
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| D::Error::custom("expected a non-negative whole number")),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Ok(None)
            } else {
                t.parse::<usize>()
                    .map(Some)
                    .map_err(|_| D::Error::custom(format!("expected a whole number, got {s:?}")))
            }
        }
        other => Err(D::Error::custom(format!("expected a number, got {other}"))),
    }
}

/// Split a command-line string into argv without invoking a shell.
pub fn split_args(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_arg = false;
    let mut chars = input.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some('"') if c == '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                } else {
                    current.push('\\');
                }
            }
            Some(_) => current.push(c),
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_arg = true;
                }
                '\\' => {
                    in_arg = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        return Err("trailing backslash in args string".into());
                    }
                }
                c if c.is_whitespace() => {
                    if in_arg {
                        args.push(std::mem::take(&mut current));
                        in_arg = false;
                    }
                }
                _ => {
                    current.push(c);
                    in_arg = true;
                }
            },
        }
    }
    if let Some(q) = quote {
        return Err(format!("unterminated {q} quote in args string"));
    }
    if in_arg {
        args.push(current);
    }
    Ok(args)
}

/// Lenient `run_command` args: an array of strings or one command-line string.
pub fn de_args<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    use serde::de::Error;
    match Value::deserialize(d)? {
        Value::Null => Ok(Vec::new()),
        Value::String(s) => split_args(&s).map_err(D::Error::custom),
        Value::Array(items) => items
            .into_iter()
            .map(|v| match v {
                Value::String(s) => Ok(s),
                other => Err(D::Error::custom(format!("args entries must be strings, got {other}"))),
            })
            .collect(),
        other => Err(D::Error::custom(format!(
            "args must be an array of strings or a command-line string, got {other}"
        ))),
    }
}

/// Format a recoverable failure for the model.
pub fn err(msg: impl std::fmt::Display) -> String {
    format!("ERROR: {msg}")
}

/// Keep the last `max` bytes of `s` (the end of command output is the useful
/// part: test summaries, compiler errors), cut on a char boundary.
pub fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!(
        "[... output truncated ...] (omitted {start} of {} bytes; showing last {} bytes)\n{}",
        s.len(),
        s.len() - start,
        &s[start..]
    )
}

/// Keep the first `max` bytes of `s`, cut on a char boundary.
pub fn head(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[... truncated, {} more bytes ...]", &s[..end], s.len() - end)
}

/// Cut one line to `max` characters.
pub fn clip_line(s: &str, max: usize) -> String {
    let s = s.trim_end();
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_and_tail_respect_char_boundaries() {
        let s = "héllo wörld";
        assert!(head(s, 2).starts_with('h'));
        let t = tail(s, 3);
        assert!(t.contains("[... output truncated ...]"));
        assert!(t.contains("omitted"), "marker should say how much was omitted: {t}");
        assert!(t.contains("of 13 bytes"), "got: {t}");
        assert_eq!(head("abc", 10), "abc");
        assert_eq!(tail("abc", 10), "abc");
    }

    #[test]
    fn clip_line_adds_ellipsis() {
        assert_eq!(clip_line("abcdef", 3), "abc…");
        assert_eq!(clip_line("abc  ", 10), "abc");
    }

    #[test]
    fn lenient_scalars_and_args() {
        #[derive(Deserialize)]
        struct S {
            #[serde(deserialize_with = "de_bool")]
            b: bool,
            #[serde(deserialize_with = "de_opt_usize")]
            n: Option<usize>,
        }
        let a: S = serde_json::from_str(r#"{"b":"true","n":"42"}"#).unwrap();
        assert!(a.b);
        assert_eq!(a.n, Some(42));
        let b: S = serde_json::from_str(r#"{"b":false,"n":null}"#).unwrap();
        assert!(!b.b);
        assert_eq!(b.n, None);
        assert!(serde_json::from_str::<S>(r#"{"b":"maybe","n":1}"#).is_err());

        assert_eq!(split_args("test --name 'my file' \"two words\"").unwrap(), vec!["test", "--name", "my file", "two words"]);
        assert_eq!(split_args("a '' b").unwrap(), vec!["a", "", "b"]);
        assert!(split_args("'unclosed").is_err());
        assert_eq!(split_args("a && b").unwrap(), vec!["a", "&&", "b"]);
    }
}
