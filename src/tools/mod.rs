//! The tools the agent can call. Every tool reports expected failures as
//! plain text (`Ok("ERROR: ...")`) so the model can read the problem and
//! correct itself, instead of the run aborting.

pub mod files;
pub mod git;
pub mod sandbox;
pub mod shell;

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
