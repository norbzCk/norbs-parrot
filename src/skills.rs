//! Discoverable skills from the workspace and global data dir, plus built-in
//! starter skills. The prompt only lists names/descriptions; `use_skill`
//! loads the full text on demand.

use crate::session;
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
};

pub const MAX_SKILLS_IN_PROMPT: usize = 12;
pub const MAX_DESCRIPTION_CHARS: usize = 120;
pub const MAX_SKILL_BYTES: usize = 6_000;

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub content: String,
    pub source: String,
}

const BUILTINS: &[(&str, &str)] = &[
    ("write-tests", include_str!("../skills/write-tests/SKILL.md")),
    ("fix-failing-test", include_str!("../skills/fix-failing-test/SKILL.md")),
    ("commit-message-style", include_str!("../skills/commit-message-style/SKILL.md")),
];

fn trim_quotes(s: &str) -> String {
    let s = s.trim();
    s.strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
        .unwrap_or(s)
        .trim()
        .to_string()
}

/// Parse YAML-ish front matter (`name`, `description`); unknown keys ignored.
pub fn parse_skill(fallback_name: &str, source: &str, content: &str) -> Skill {
    let mut name = None;
    let mut description = None;
    let mut body = content;
    if let Some(rest) = content.strip_prefix("---") {
        if let Some((front, after)) = rest.split_once("\n---") {
            for line in front.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    match k.trim().to_ascii_lowercase().as_str() {
                        "name" => name = Some(trim_quotes(v)),
                        "description" => description = Some(trim_quotes(v)),
                        _ => {}
                    }
                }
            }
            body = after.trim_start_matches(['\r', '\n']);
        }
    }
    let name = name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| fallback_name.to_string());
    let mut description = description.unwrap_or_default();
    if description.trim().is_empty() {
        description = body
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .to_string();
    }
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        description = format!(
            "{}…",
            description.chars().take(MAX_DESCRIPTION_CHARS - 1).collect::<String>()
        );
    }
    Skill { name, description, content: content.to_string(), source: source.to_string() }
}

fn load_dir(dir: &Path, into: &mut BTreeMap<String, Skill>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let file = path.join("SKILL.md");
            if let Ok(content) = fs::read_to_string(&file) {
                let fallback = path.file_name().and_then(|n| n.to_str()).unwrap_or("skill").to_string();
                let skill = parse_skill(&fallback, &file.to_string_lossy(), &content);
                into.insert(skill.name.to_ascii_lowercase(), skill);
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            if let Ok(content) = fs::read_to_string(&path) {
                let fallback = path.file_stem().and_then(|n| n.to_str()).unwrap_or("skill").to_string();
                let skill = parse_skill(&fallback, &path.to_string_lossy(), &content);
                into.insert(skill.name.to_ascii_lowercase(), skill);
            }
        }
    }
}

/// Merge built-ins, global `<data dir>/skills/`, and workspace
/// `.norbs-parrot/skills/` (workspace wins on name collisions).
pub fn discover(workspace: &Path) -> Vec<Skill> {
    let mut map = BTreeMap::new();
    for (name, content) in BUILTINS {
        let skill = parse_skill(name, "built-in", content);
        map.insert(skill.name.to_ascii_lowercase(), skill);
    }
    load_dir(&session::data_dir().join("skills"), &mut map);
    load_dir(&workspace.join(".norbs-parrot/skills"), &mut map);
    map.into_values().collect()
}

pub fn find(workspace: &Path, name: &str) -> Option<Skill> {
    let key = name.trim().to_ascii_lowercase();
    discover(workspace).into_iter().find(|s| s.name.to_ascii_lowercase() == key)
}

/// Prompt section listing at most 12 skills with descriptions <=120 chars.
pub fn prompt_section(workspace: &Path) -> Option<String> {
    let skills = discover(workspace);
    if skills.is_empty() {
        return None;
    }
    let mut out = String::from(
        "## Skills\nCall use_skill with a skill name when it matches the task.\n",
    );
    for s in skills.iter().take(MAX_SKILLS_IN_PROMPT) {
        let name: String = s.name.chars().take(64).collect();
        out.push_str(&format!("- {}: {}\n", name, s.description));
    }
    Some(out)
}

/// Content returned by `use_skill`, capped at 6 KB.
pub fn load_for_tool(workspace: &Path, name: &str) -> Result<String, String> {
    let skill = find(workspace, name).ok_or_else(|| format!("unknown skill '{name}'"))?;
    let mut out = skill.content.trim().to_string();
    if out.len() > MAX_SKILL_BYTES {
        let mut end = MAX_SKILL_BYTES;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push_str("\n[... skill truncated at 6000 bytes ...]");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_ws(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("np-skills-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join(".norbs-parrot/skills/custom")).unwrap();
        d
    }

    #[test]
    fn parses_front_matter_and_workspace_overrides() {
        let ws = temp_ws("parse");
        fs::write(
            ws.join(".norbs-parrot/skills/custom/SKILL.md"),
            "---\nname: else\ndescription: custom desc\n---\nDo the thing.\n",
        )
        .unwrap();
        let skills = discover(&ws);
        let custom = skills.iter().find(|s| s.name == "else").unwrap();
        assert_eq!(custom.description, "custom desc");
        assert!(custom.content.contains("Do the thing."));
        // built-ins are present by default
        assert!(skills.iter().any(|s| s.name == "write-tests"));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn prompt_section_is_bounded() {
        let ws = temp_ws("prompt");
        for i in 0..30 {
            let d = ws.join(format!(".norbs-parrot/skills/s{i}"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("SKILL.md"), format!("---\nname: s{i}\ndescription: {}\n---\nbody", "x".repeat(300))).unwrap();
        }
        let text = prompt_section(&ws).unwrap();
        let listed = text.lines().filter(|l| l.starts_with("- ")).count();
        assert!(listed <= MAX_SKILLS_IN_PROMPT);
        assert!(text.lines().all(|l| l.chars().count() <= MAX_DESCRIPTION_CHARS + 10));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn tool_content_capped() {
        let ws = temp_ws("cap");
        let d = ws.join(".norbs-parrot/skills/big");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("SKILL.md"), "x".repeat(10_000)).unwrap();
        let out = load_for_tool(&ws, "big").unwrap();
        assert!(out.len() <= MAX_SKILL_BYTES + 80);
        assert!(load_for_tool(&ws, "missing").is_err());
        let _ = fs::remove_dir_all(&ws);
    }
}
