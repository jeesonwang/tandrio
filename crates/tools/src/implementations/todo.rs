use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use schemars::JsonSchema;
use serde::Deserialize;

use crate::tool::{Tool, ToolContext, ToolRunResult};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

impl TodoStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: TodoStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct TodoUpdate {
    #[schemars(description = "Unique identifier for the todo item")]
    pub id: String,
    #[serde(default)]
    #[schemars(description = "The description/content of the todo item")]
    pub content: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "The status of the todo item: pending, in_progress, completed, or cancelled"
    )]
    pub status: Option<TodoStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodoListSnapshot {
    pub generation: u64,
    pub items: Vec<TodoItem>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TodoState {
    items: Vec<TodoItem>,
    generation: u64,
}

impl TodoState {
    pub fn items(&self) -> &[TodoItem] {
        &self.items
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

pub fn apply_todos(
    state: &mut TodoState,
    merge: bool,
    updates: &[TodoUpdate],
) -> Result<(), String> {
    if let Some(id) = duplicate_id(updates) {
        return Err(format!(
            "Duplicate todo ID in request: \"{id}\". Each todo item must have a unique ID."
        ));
    }
    let status_only = !state.items.is_empty()
        && !updates.is_empty()
        && updates.iter().all(|update| {
            no_content(update.content.as_deref())
                && state.items.iter().any(|item| item.id == update.id)
        });
    if merge || status_only {
        merge_items(state, updates);
    } else {
        replace_items(state, updates);
    }
    state.generation = state.generation.saturating_add(1);
    Ok(())
}

pub fn format_prompt(items: &[TodoItem]) -> String {
    if items.is_empty() {
        return "No tasks currently tracked.".to_string();
    }
    let mut out = String::new();
    for item in items {
        use std::fmt::Write;
        let _ = writeln!(
            out,
            "- [{}] {}: {}",
            item.status.as_str(),
            item.id,
            item.content
        );
    }
    out
}

fn duplicate_id(updates: &[TodoUpdate]) -> Option<&str> {
    let mut seen = HashSet::new();
    for update in updates {
        if !seen.insert(update.id.as_str()) {
            return Some(update.id.as_str());
        }
    }
    None
}

fn no_content(content: Option<&str>) -> bool {
    content.is_none_or(str::is_empty)
}

fn content_or_id(content: Option<&str>, id: &str) -> String {
    match content {
        Some(text) if !text.is_empty() => text.to_string(),
        _ => id.to_string(),
    }
}

fn replace_items(state: &mut TodoState, updates: &[TodoUpdate]) {
    state.items.clear();
    for update in updates {
        state.items.push(new_item(update));
    }
}

fn merge_items(state: &mut TodoState, updates: &[TodoUpdate]) {
    for update in updates {
        if let Some(item) = state.items.iter_mut().find(|item| item.id == update.id) {
            if let Some(text) = update.content.as_deref().filter(|text| !text.is_empty()) {
                item.content = text.to_string();
            }
            if let Some(status) = update.status {
                item.status = status;
            }
        } else {
            state.items.push(new_item(update));
        }
    }
}

fn new_item(update: &TodoUpdate) -> TodoItem {
    TodoItem {
        content: content_or_id(update.content.as_deref(), &update.id),
        id: update.id.clone(),
        status: update.status.unwrap_or(TodoStatus::Pending),
    }
}

fn default_merge() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TodoWriteArgs {
    #[serde(default = "default_merge")]
    #[schemars(
        description = "Optional. When true (default), merges the provided todos into the existing list by id — send only the items you are changing, and to flip status without changing content send just id + status. When false, the provided todos replace the existing list."
    )]
    pub merge: bool,
    #[schemars(description = "Array of todo items to write to the workspace")]
    pub todos: Vec<TodoUpdate>,
}

pub struct TodoWriteTool {
    pub todos: Arc<Mutex<TodoState>>,
}

#[async_trait::async_trait]
impl Tool for TodoWriteTool {
    type Args = TodoWriteArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "todo_write"
    }

    fn description(&self) -> &'static str {
        "Create and manage a structured task list. The user sees this list live — it is your primary way to show progress.\n\nUse for any task with 3+ steps. Skip for trivial single-step work."
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let mut state = self.todos.lock().expect("todos");
        match apply_todos(&mut state, args.merge, &args.todos) {
            Ok(()) => {
                let prompt = format_prompt(state.items());
                let snapshot = TodoListSnapshot {
                    generation: state.generation(),
                    items: state.items().to_vec(),
                };
                ToolRunResult::new(true, prompt, "todos").with_todo_list(snapshot)
            }
            Err(message) => ToolRunResult::new(false, message.clone(), message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{is_auto_allow, ToolBridge, ToolContext};
    use tokio_util::sync::CancellationToken;

    fn item(id: &str, content: &str, status: TodoStatus) -> TodoItem {
        TodoItem {
            id: id.into(),
            content: content.into(),
            status,
        }
    }

    fn upd(id: &str, content: Option<&str>, status: Option<TodoStatus>) -> TodoUpdate {
        TodoUpdate {
            id: id.into(),
            content: content.map(str::to_string),
            status,
        }
    }

    #[test]
    fn todo_write_replace_orders_then_clears() {
        let mut state = TodoState::default();
        apply_todos(
            &mut state,
            false,
            &[
                upd("b", Some("second"), Some(TodoStatus::Pending)),
                upd("a", Some("first"), None),
            ],
        )
        .unwrap();
        assert_eq!(
            state.items(),
            &[
                item("b", "second", TodoStatus::Pending),
                item("a", "first", TodoStatus::Pending),
            ]
        );
        apply_todos(
            &mut state,
            false,
            &[upd("c", Some("only"), Some(TodoStatus::Completed))],
        )
        .unwrap();
        assert_eq!(state.items(), &[item("c", "only", TodoStatus::Completed)]);
    }

    #[test]
    fn todo_write_merge_keeps_place_and_appends() {
        let mut state = TodoState::default();
        apply_todos(
            &mut state,
            true,
            &[
                upd("a", Some("read"), Some(TodoStatus::Pending)),
                upd("b", Some("paint"), Some(TodoStatus::Pending)),
            ],
        )
        .unwrap();
        apply_todos(
            &mut state,
            true,
            &[upd("a", None, Some(TodoStatus::Completed))],
        )
        .unwrap();
        apply_todos(&mut state, true, &[upd("c", None, None)]).unwrap();
        assert_eq!(
            state.items(),
            &[
                item("a", "read", TodoStatus::Completed),
                item("b", "paint", TodoStatus::Pending),
                item("c", "c", TodoStatus::Pending),
            ]
        );
    }

    #[test]
    fn todo_write_empty_content_keeps_existing_text() {
        let mut state = TodoState::default();
        apply_todos(&mut state, false, &[upd("a", Some("read"), None)]).unwrap();
        apply_todos(
            &mut state,
            true,
            &[upd("a", Some(""), Some(TodoStatus::InProgress))],
        )
        .unwrap();
        assert_eq!(state.items(), &[item("a", "read", TodoStatus::InProgress)]);
    }

    #[test]
    fn todo_write_explicit_false_still_merges_status_only_updates() {
        let mut state = TodoState::default();
        apply_todos(&mut state, false, &[upd("a", Some("read"), None)]).unwrap();
        apply_todos(
            &mut state,
            false,
            &[upd("a", None, Some(TodoStatus::Completed))],
        )
        .unwrap();
        assert_eq!(state.items(), &[item("a", "read", TodoStatus::Completed)]);
    }

    #[test]
    fn todo_write_false_replaces_when_content_or_new_id_is_present() {
        let mut state = TodoState::default();
        apply_todos(&mut state, false, &[upd("a", Some("read"), None)]).unwrap();
        apply_todos(
            &mut state,
            false,
            &[upd("a", Some(" "), Some(TodoStatus::Completed))],
        )
        .unwrap();
        assert_eq!(state.items(), &[item("a", " ", TodoStatus::Completed)]);

        apply_todos(
            &mut state,
            false,
            &[upd("b", None, Some(TodoStatus::Pending))],
        )
        .unwrap();
        assert_eq!(state.items(), &[item("b", "b", TodoStatus::Pending)]);
    }

    #[test]
    fn todo_write_duplicate_id_leaves_state() {
        let mut state = TodoState::default();
        apply_todos(&mut state, false, &[upd("a", Some("read"), None)]).unwrap();
        let error = apply_todos(
            &mut state,
            true,
            &[upd("b", Some("one"), None), upd("b", Some("two"), None)],
        )
        .unwrap_err();
        assert_eq!(
            error,
            "Duplicate todo ID in request: \"b\". Each todo item must have a unique ID."
        );
        assert_eq!(state.items(), &[item("a", "read", TodoStatus::Pending)]);
    }

    #[test]
    fn todo_write_empty_id_is_a_real_id() {
        let mut state = TodoState::default();
        apply_todos(&mut state, false, &[upd("", None, None)]).unwrap();
        assert_eq!(state.items(), &[item("", "", TodoStatus::Pending)]);
        let error = apply_todos(
            &mut state,
            true,
            &[upd("", None, None), upd("", Some("x"), None)],
        )
        .unwrap_err();
        assert!(error.contains("\"\""));
        assert_eq!(state.items().len(), 1);
    }

    #[test]
    fn todo_write_empty_array_merges_or_clears() {
        let mut state = TodoState::default();
        apply_todos(&mut state, false, &[upd("a", Some("read"), None)]).unwrap();
        apply_todos(&mut state, true, &[]).unwrap();
        assert_eq!(state.items().len(), 1);
        apply_todos(&mut state, false, &[]).unwrap();
        assert!(state.items().is_empty());
    }

    #[test]
    fn todo_write_prompt_text_format() {
        assert_eq!(format_prompt(&[]), "No tasks currently tracked.");
        let text = format_prompt(&[
            item("a", "read", TodoStatus::Pending),
            item("b", "paint", TodoStatus::InProgress),
            item("c", "drop", TodoStatus::Cancelled),
            item("d", "done", TodoStatus::Completed),
        ]);
        assert_eq!(
            text,
            "- [pending] a: read\n- [in_progress] b: paint\n- [cancelled] c: drop\n- [completed] d: done\n"
        );
    }

    #[tokio::test]
    async fn todo_write_tool_shares_bridge_state_and_rejects_bad_args() {
        let bridge = ToolBridge::mvp();
        let cwd = std::path::PathBuf::from("/tmp");
        let ok = bridge
            .call(
                ToolContext::new(cwd.clone(), CancellationToken::new()),
                "todo_write",
                serde_json::json!({"todos":[{"id":"a","content":"read"}]}),
                "c1",
            )
            .await;
        assert!(ok.ok);
        assert_eq!(ok.summary, "todos");
        assert_eq!(ok.prompt_text, "- [pending] a: read\n");
        assert!(ok.display.is_none());

        let extra = bridge
            .call(
                ToolContext::new(cwd.clone(), CancellationToken::new()),
                "todo_write",
                serde_json::json!({"todos":[{"id":"a","content":null}],"note":true}),
                "c1b",
            )
            .await;
        assert!(extra.ok, "unknown fields and null content stay valid");
        assert_eq!(extra.prompt_text, "- [pending] a: read\n");

        let merged = bridge
            .call(
                ToolContext::new(cwd.clone(), CancellationToken::new()),
                "todo_write",
                serde_json::json!({"todos":[{"id":"a","status":"completed"}]}),
                "c2",
            )
            .await;
        assert_eq!(merged.prompt_text, "- [completed] a: read\n");
        assert_eq!(
            bridge.todo_items(),
            vec![item("a", "read", TodoStatus::Completed)]
        );

        let bad = bridge
            .call(
                ToolContext::new(cwd.clone(), CancellationToken::new()),
                "todo_write",
                serde_json::json!({"merge": null, "todos": []}),
                "c3",
            )
            .await;
        assert!(!bad.ok);
        assert_eq!(bad.prompt_text, "invalid arguments");
        assert_eq!(bad.summary, "invalid arguments");
        assert_eq!(bridge.todo_items().len(), 1);

        let missing = bridge
            .call(
                ToolContext::new(cwd.clone(), CancellationToken::new()),
                "todo_write",
                serde_json::json!({"merge": true}),
                "c4",
            )
            .await;
        assert_eq!(missing.prompt_text, "invalid arguments");
        let bad_status = bridge
            .call(
                ToolContext::new(cwd, CancellationToken::new()),
                "todo_write",
                serde_json::json!({"todos":[{"id":"a","status":"done"}]}),
                "c5",
            )
            .await;
        assert_eq!(bad_status.prompt_text, "invalid arguments");
        assert_eq!(bridge.todo_items().len(), 1);

        let defs = bridge.tool_definitions();
        let spec = defs.iter().find(|spec| spec.name == "todo_write").unwrap();
        assert_eq!(
            spec.description,
            "Create and manage a structured task list. The user sees this list live — it is your primary way to show progress.\n\nUse for any task with 3+ steps. Skip for trivial single-step work."
        );
        let parameters = spec.parameters.to_string();
        assert!(parameters.contains("in_progress"));
        assert!(parameters.contains("cancelled"));
        assert!(is_auto_allow("todo_write"));
    }

    #[tokio::test]
    async fn todo_write_snapshot_stays_with_the_call_that_wrote_it() {
        let bridge = ToolBridge::mvp();
        let cwd = std::path::PathBuf::from("/tmp");
        let first = bridge
            .call(
                ToolContext::new(cwd.clone(), CancellationToken::new()),
                "todo_write",
                serde_json::json!({"todos":[{"id":"a","content":"one"}]}),
                "c1",
            )
            .await;
        let second = bridge
            .call(
                ToolContext::new(cwd, CancellationToken::new()),
                "todo_write",
                serde_json::json!({"merge":false,"todos":[{"id":"b","content":"two"}]}),
                "c2",
            )
            .await;
        let first_list = first.todo_list.expect("first snapshot");
        let second_list = second.todo_list.expect("second snapshot");
        assert_eq!(
            first_list.items,
            vec![item("a", "one", TodoStatus::Pending)]
        );
        assert_eq!(first.prompt_text, format_prompt(&first_list.items));
        assert!(first_list.generation < second_list.generation);
        assert_eq!(
            second_list.items,
            vec![item("b", "two", TodoStatus::Pending)]
        );
        assert_eq!(second.prompt_text, format_prompt(&second_list.items));
        assert!(!first.prompt_text.contains("two"));
    }
}
