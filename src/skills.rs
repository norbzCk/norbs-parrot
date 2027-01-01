//! Discoverable skills from the workspace and global data dir, plus built-in
//! starter skills. The prompt only lists names/descriptions; `use_skill`
//! loads the full text on demand.

use crate::session;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub const MAX_SKILLS_IN_PROMPT: usize = 12;
pub const MAX_DESCRIPTION_CHARS: usize = 120;
pub const MAX_SKILL_BYTES: usize = 6_000;
pub const MAX_SKILL_NAME_CHARS: usize = 48;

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
        "## Skills\nCall use_skill when a skill matches the task; use save_skill to save a reusable procedure.\n",
    );
    for s in skills.iter().take(MAX_SKILLS_IN_PROMPT) {
        let name: String = s.name.chars().take(64).collect();
        out.push_str(&format!("- {}: {}\n", name, s.description));
    }
    Some(out)
}


/// Validate and normalize a skill slug. Only lowercase ASCII letters, digits,
/// `-` and `_` are allowed, so the name can never escape the skills folder.
pub fn validate_skill_name(name: &str) -> Result<String, String> {
    let slug = name.trim().to_ascii_lowercase();
    if slug.is_empty() {
        return Err("skill name must not be empty".into());
    }
    if slug.chars().count() > MAX_SKILL_NAME_CHARS {
        return Err(format!("skill name is too long (max {MAX_SKILL_NAME_CHARS} chars)"));
    }
    if !slug.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        return Err("skill name must start with a letter or digit".into());
    }
    if !slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_') {
        return Err("skill name may only contain letters, digits, '-' and '_'".into());
    }
    Ok(slug)
}

fn skill_root(workspace: &Path, scope: &str) -> Result<PathBuf, String> {
    match scope.trim().to_ascii_lowercase().as_str() {
        "workspace" | "project" | "" => Ok(workspace.join(".norbs-parrot/skills")),
        "global" => Ok(session::data_dir().join("skills")),
        other => Err(format!("unknown skill scope '{other}'; use workspace or global")),
    }
}

fn clean_description(description: &str) -> Result<String, String> {
    let desc = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if desc.is_empty() {
        return Err("skill description must not be empty".into());
    }
    if desc.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(format!("skill description is too long (max {MAX_DESCRIPTION_CHARS} chars)"));
    }
    if desc.contains("---") {
        return Err("skill description must not contain '---'".into());
    }
    Ok(desc)
}

/// Save a reusable procedure as a `SKILL.md` file under the workspace or
/// global skills directory. It is discovered automatically next session.
/// Normalize a human skill name ("My Procedure") to a safe slug and validate it.
pub fn normalize_skill_name(name: &str) -> Result<String, String> {
    let raw = name.trim();
    if raw.contains('/') || raw.contains('\\') || raw.contains("..") || raw.contains('\0') {
        return Err("skill name must be a plain name (no path separators or '..')".into());
    }
    let normalized: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    validate_skill_name(normalized.trim_matches('-'))
}

/// Save a reusable procedure as a `SKILL.md` file under the workspace or
/// global skills directory. It is discovered automatically next session.
pub fn save_skill(
    workspace: &Path,
    scope: &str,
    name: &str,
    description: &str,
    content: &str,
    overwrite: bool,
) -> Result<String, String> {
    let slug = normalize_skill_name(name)?;
    let description = clean_description(description)?;
    let body = content.trim();
    if body.is_empty() {
        return Err("skill content must not be empty".into());
    }
    if body.len() > MAX_SKILL_BYTES {
        return Err(format!("skill content is too large ({} bytes; max {MAX_SKILL_BYTES})", body.len()));
    }
    if body.contains("\0") {
        return Err("skill content must not contain NUL bytes".into());
    }
    if crate::memory::looks_secret(body) || crate::memory::looks_secret(&description) {
        return Err("refusing to save a skill that looks like a secret".into());
    }
    let root = skill_root(workspace, scope)?;
    let dir = root.join(&slug);
    let path = dir.join("SKILL.md");
    if path.exists() && !overwrite {
        return Err(format!("skill '{slug}' already exists; set overwrite=true to replace it"));
    }
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create skills folder: {e}"))?;
    let rendered = format!("---\nname: {slug}\ndescription: {description}\n---\n\n{body}\n");
    fs::write(&path, rendered).map_err(|e| format!("cannot write skill '{slug}': {e}"))?;
    Ok(format!("saved skill '{slug}' ({scope}) at {}", path.display()))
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
    #[test]
    fn save_skill_roundtrips_and_aux_guards() {
        let ws = temp_ws("save");
        let data = temp_ws("save-data");
        let old = std::env::var_os("XDG_DATA_HOME");
        std::env::set_var("XDG_DATA_HOME", &data);
        let msg = save_skill(&ws, "workspace", "My Procedure", "Run checks", "Step 1\nStep 2", false).unwrap();
        assert!(msg.contains("my-procedure"));
        let skill = find(&ws, "my-procedure").unwrap();
        assert_eq!(skill.description, "Run checks");
        assert!(skill.content.contains("Step 2"));
        assert!(save_skill(&ws, "workspace", "my-procedure", "Run checks", "again", false).is_err());
        assert!(save_skill(&ws, "workspace", "my-procedure", "Run checks", "again", true).is_ok());
        assert!(save_skill(&ws, "workspace", "../escape", "d", "body", false).is_err());
        assert!(save_skill(&ws, "workspace", "ok", "d", "password = hunter2", false).is_err());
        assert!(save_skill(&ws, "workspace", "ok2", "d", &"x".repeat(MAX_SKILL_BYTES + 1), false).is_err());
        assert!(save_skill(&ws, "global", "global-skill", "Global desc", "Global body", false).is_ok());
        assert!(find(&ws, "global-skill").is_some());
        match old {
            Some(v) => std::env::set_var("XDG_DATA_HOME", v),
            None => std::env::remove_var("XDG_DATA_HOME"),
        }
        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&data);
    }

}
