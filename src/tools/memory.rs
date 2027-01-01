//! `remember` and `use_skill`: persistent notes and on-demand skill loading.

use super::{err, head};
use crate::{
    memory,
    policy::{Action, Policy},
    skills,
};
use rig::tool::{Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::{convert::Infallible, path::PathBuf, sync::Arc};

#[derive(Clone)]
pub struct Remember {
    pub policy: Arc<Policy>,
    pub workspace: PathBuf,
}

#[derive(Deserialize)]
pub struct RememberArgs {
    note: String,
    #[serde(default)]
    scope: Option<String>,
}

impl Tool for Remember {
    const NAME: &'static str = "remember";
    type Args = RememberArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Save a short note (max 200 chars) for future sessions; scope is workspace or global.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "note": { "type": "string", "description": "one-line fact, preference or convention" },
                "scope": { "type": "string", "enum": ["workspace", "global"], "description": "default workspace" }
            },
            "required": ["note"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let scope = args.scope.as_deref().unwrap_or("workspace").trim().to_ascii_lowercase();
        if let Err(e) = memory::validate_note(&args.note) {
            return Ok(err(e));
        }
        if let Err(e) = memory::file_for(&self.workspace, &scope) {
            return Ok(err(e));
        }
        if let Err(reason) = self
            .policy
            .authorize(Action::Remember { note: args.note.clone(), scope: scope.clone() })
            .await
        {
            return Ok(err(reason));
        }
        Ok(match memory::add_note(&self.workspace, &scope, &args.note) {
            Ok(msg) => msg,
            Err(e) => err(e),
        })
    }
}

#[derive(Clone)]
pub struct SaveSkill {
    pub policy: Arc<Policy>,
    pub workspace: PathBuf,
}

#[derive(Deserialize)]
pub struct SaveSkillArgs {
    name: String,
    description: String,
    content: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    overwrite: bool,
}

impl Tool for SaveSkill {
    const NAME: &'static str = "save_skill";
    type Args = SaveSkillArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Save a reusable procedure as a skill file (workspace or global) that is listed next session.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "short slug, e.g. write-tests" },
                "description": { "type": "string", "description": "one-line summary (max 120 chars)" },
                "content": { "type": "string", "description": "step-by-step procedure (max 6000 bytes)" },
                "scope": { "type": "string", "enum": ["workspace", "global"], "description": "default workspace" },
                "overwrite": { "type": "boolean", "description": "replace an existing skill of the same name" }
            },
            "required": ["name", "description", "content"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let scope = args.scope.as_deref().unwrap_or("workspace").trim().to_ascii_lowercase();
        let slug = match skills::normalize_skill_name(&args.name) {
            Ok(slug) => slug,
            Err(e) => return Ok(err(e)),
        };
        let preview = format!("name: {}\ndescription: {}\n\n{}", slug, args.description, head(&args.content, 800));
        if let Err(reason) = self
            .policy
            .authorize(Action::Edit {
                title: format!("Save skill '{slug}' ({scope})"),
                detail: preview,
            })
            .await
        {
            return Ok(err(reason));
        }
        Ok(match skills::save_skill(
            &self.workspace,
            &scope,
            &slug,
            &args.description,
            &args.content,
            args.overwrite,
        ) {
            Ok(msg) => msg,
            Err(e) => err(e),
        })
    }
}

#[derive(Clone)]
pub struct UseSkill {
    pub workspace: PathBuf,
}

#[derive(Deserialize)]
pub struct UseSkillArgs {
    name: String,
}

impl Tool for UseSkill {
    const NAME: &'static str = "use_skill";
    type Args = UseSkillArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Load the instructions for a skill listed in the prompt (max 6 KB).".into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "skill name, e.g. write-tests" }
            },
            "required": ["name"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        Ok(match skills::load_for_tool(&self.workspace, &args.name) {
            Ok(content) => head(&content, skills::MAX_SKILL_BYTES),
            Err(e) => err(e),
        })
    }
}
