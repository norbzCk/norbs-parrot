//! The todo checklist: the model replaces the whole list, and the list lives
//! in memory for the session (and is saved with the session in chat).

use crate::tools::err;
use rig::tool::{Tool, ToolContext};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

pub const MAX_ITEMS: usize = 50;
pub const MAX_CONTENT_CHARS: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

impl TodoStatus {
    fn mark(self) -> &'static str {
        match self {
            TodoStatus::Pending => " ",
            TodoStatus::InProgress => "~",
            TodoStatus::Completed => "x",
        }
    }
}

// Deserialize through a helper so session files stay backward compatible:
// a missing status defaults to pending, and unknown statuses are rejected.
#[derive(Deserialize)]
struct RawItem {
    content: String,
    #[serde(default)]
    status: TodoStatus,
}

impl<'de> Deserialize<'de> for TodoItem {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = RawItem::deserialize(d)?;
        Ok(TodoItem { content: raw.content.trim().to_string(), status: raw.status })
    }
}

impl Serialize for TodoItem {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("TodoItem", 2)?;
        st.serialize_field("content", &self.content)?;
        st.serialize_field("status", &self.status)?;
        st.end()
    }
}

pub type TodoStore = Arc<Mutex<Vec<TodoItem>>>;

pub fn new_store(initial: Vec<TodoItem>) -> TodoStore {
    Arc::new(Mutex::new(initial))
}

pub fn snapshot(store: &TodoStore) -> Vec<TodoItem> {
    store.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn clear(store: &TodoStore) {
    store.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Validate a proposed list, returning a trimmed copy or a model-readable error.
pub fn validate(items: &[TodoItem]) -> Result<Vec<TodoItem>, String> {
    if items.len() > MAX_ITEMS {
        return Err(format!("too many todos ({}); keep at most {MAX_ITEMS}", items.len()));
    }
    let mut out = Vec::with_capacity(items.len());
    let mut in_progress = 0usize;
    for (i, item) in items.iter().enumerate() {
        let content = item.content.trim();
        if content.is_empty() {
            return Err(format!("todo {} has empty content", i + 1));
        }
        if content.chars().count() > MAX_CONTENT_CHARS {
            return Err(format!("todo {} is too long (max {MAX_CONTENT_CHARS} characters)", i + 1));
        }
        if item.status == TodoStatus::InProgress {
            in_progress += 1;
        }
        out.push(TodoItem { content: content.to_string(), status: item.status });
    }
    if in_progress > 1 {
        return Err("only one todo can be in_progress at a time".into());
    }
    Ok(out)
}

/// Replace the full list if valid. Returns the stored list or an error string.
pub fn replace(store: &TodoStore, items: Vec<TodoItem>) -> Result<Vec<TodoItem>, String> {
    let clean = validate(&items)?;
    *store.lock().unwrap_or_else(|e| e.into_inner()) = clean.clone();
    Ok(clean)
}

pub fn render(items: &[TodoItem]) -> String {
    if items.is_empty() {
        return "Todo list is empty.".into();
    }
    let done = items.iter().filter(|i| i.status == TodoStatus::Completed).count();
    let mut out = format!("Todo list ({done}/{} done):\n", items.len());
    for (i, item) in items.iter().enumerate() {
        out.push_str(&format!("{}. [{}] {}\n", i + 1, item.status.mark(), item.content));
    }
    out.trim_end().to_string()
}

pub struct TodoWrite {
    pub store: TodoStore,
}

#[derive(Deserialize)]
pub struct TodoArgs {
    todos: Vec<TodoItem>,
}

impl Tool for TodoWrite {
    const NAME: &'static str = "todo_write";
    type Args = TodoArgs;
    type Output = String;
    type Error = std::convert::Infallible;

    fn description(&self) -> String {
        "Replace the full todo checklist for a multi-step task. Items have content and status: \
         pending, in_progress (at most one) or completed."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {"type": "string"},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]}
                        },
                        "required": ["content", "status"]
                    }
                }
            },
            "required": ["todos"]
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: TodoArgs) -> Result<String, Self::Error> {
        Ok(match replace(&self.store, args.todos) {
            Ok(items) => render(&items),
            Err(e) => err(e),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(content: &str, status: TodoStatus) -> TodoItem {
        TodoItem { content: content.into(), status }
    }

    #[test]
    fn validates_unique_in_progress_and_content() {
        let items = vec![
            item("one", TodoStatus::InProgress),
            item("two", TodoStatus::Pending),
        ];
        assert!(validate(&items).is_ok());
        assert!(validate(&[item(" ", TodoStatus::Pending)]).is_err());
        assert!(validate(&[
            item("one", TodoStatus::InProgress),
            item("two", TodoStatus::InProgress),
        ])
        .unwrap_err()
        .contains("one todo"));
    }

    #[test]
    fn replaces_full_list_and_renders() {
        let store = new_store(Vec::new());
        let first = replace(&store, vec![item("a", TodoStatus::Completed), item("b", TodoStatus::InProgress)]).unwrap();
        assert_eq!(first.len(), 2);
        let second = replace(&store, vec![item("a", TodoStatus::Completed), item("b", TodoStatus::Completed)]).unwrap();
        assert_eq!(snapshot(&store), second);
        let text = render(&second);
        assert!(text.contains("2/2 done"));
        assert!(text.contains("1. [x] a"));
        assert!(text.contains("2. [x] b"));
        assert!(replace(&store, vec![item("x", TodoStatus::InProgress), item("y", TodoStatus::InProgress)]).is_err());
        assert_eq!(snapshot(&store).len(), 2, "invalid replacement leaves the old list intact");
        clear(&store);
        assert_eq!(render(&snapshot(&store)), "Todo list is empty.");
    }

    #[test]
    fn item_json_defaults_status_and_roundtrips() {
        let old: TodoItem = serde_json::from_str(r#"{"content":"  hi  "}"#).unwrap();
        assert_eq!(old, item("hi", TodoStatus::Pending));
        let json = serde_json::to_string(&item("x", TodoStatus::InProgress)).unwrap();
        assert!(json.contains("in_progress"));
        let back: TodoItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back, item("x", TodoStatus::InProgress));
    }
}
