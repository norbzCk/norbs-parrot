use super::{head, sandbox::Sandbox};
use rig::tool::{Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::convert::Infallible;

const MAX_READ: usize = 20_000;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", "__pycache__", ".venv"];

// ---------------- read_file ----------------

#[derive(Clone)]
pub struct ReadFile(pub Sandbox);

#[derive(Deserialize)]
pub struct ReadArgs {
    path: String,
}

impl Tool for ReadFile {
    const NAME: &'static str = "read_file";
    type Args = ReadArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Read a text file from the workspace. Path is relative to the workspace root.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": { "path": { "type": "string", "description": "e.g. src/main.rs" } },
            "required": ["path"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let path = match self.0.resolve(&args.path) {
            Ok(p) => p,
            Err(e) => return Ok(format!("ERROR: {e}")),
        };
        Ok(match tokio::fs::read_to_string(&path).await {
            Ok(text) => head(&text, MAX_READ),
            Err(e) => format!("ERROR: cannot read '{}': {e}", args.path),
        })
    }
}

// ---------------- write_file ----------------

#[derive(Clone)]
pub struct WriteFile(pub Sandbox);

#[derive(Deserialize)]
pub struct WriteArgs {
    path: String,
    content: String,
}

impl Tool for WriteFile {
    const NAME: &'static str = "write_file";
    type Args = WriteArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "Create or overwrite a text file in the workspace with the full given content. \
         Parent folders are created. Read the file first if it already exists."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "e.g. tests/test_api.py" },
                "content": { "type": "string", "description": "the complete new file content" }
            },
            "required": ["path", "content"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let path = match self.0.resolve(&args.path) {
            Ok(p) => p,
            Err(e) => return Ok(format!("ERROR: {e}")),
        };
        if let Some(parent) = path.parent() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                return Ok(format!("ERROR: cannot create folder: {e}"));
            }
        }
        Ok(match tokio::fs::write(&path, &args.content).await {
            Ok(()) => format!("wrote {} bytes to {}", args.content.len(), args.path),
            Err(e) => format!("ERROR: cannot write '{}': {e}", args.path),
        })
    }
}

// ---------------- list_dir ----------------

#[derive(Clone)]
pub struct ListDir(pub Sandbox);

#[derive(Deserialize)]
pub struct ListArgs {
    #[serde(default)]
    path: Option<String>,
}

impl Tool for ListDir {
    const NAME: &'static str = "list_dir";
    type Args = ListArgs;
    type Output = String;
    type Error = Infallible;

    fn description(&self) -> String {
        "List the files and folders in a workspace directory (not recursive). \
         Omit path for the workspace root. Folders end with '/'."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": { "path": { "type": "string", "description": "folder, default is the root" } }
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let rel = args.path.unwrap_or_else(|| ".".into());
        let dir = match self.0.resolve(&rel) {
            Ok(p) => p,
            Err(e) => return Ok(format!("ERROR: {e}")),
        };
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(e) => return Ok(format!("ERROR: cannot list '{rel}': {e}")),
        };
        let mut names = Vec::new();
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            if SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
            names.push(if is_dir { format!("{name}/") } else { name });
        }
        names.sort();
        Ok(if names.is_empty() { "(empty)".into() } else { names.join("\n") })
    }
}
