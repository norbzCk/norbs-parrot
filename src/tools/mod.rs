//! The tools the agent can call. Every tool reports expected failures as
//! plain text (`Ok("ERROR: ...")`) so the model can read the problem and
//! correct itself, instead of the run aborting.

pub mod files;
pub mod git;
pub mod sandbox;
pub mod search;
pub mod shell;
pub mod todo;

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
    format!("[... output truncated ...]\n{}", &s[start..])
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
        assert!(tail(s, 3).contains("[... output truncated ...]"));
        assert_eq!(head("abc", 10), "abc");
        assert_eq!(tail("abc", 10), "abc");
    }

    #[test]
    fn clip_line_adds_ellipsis() {
        assert_eq!(clip_line("abcdef", 3), "abc…");
        assert_eq!(clip_line("abc  ", 10), "abc");
    }
}
