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

pub const MAX_TODO_ITEMS: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TodoUpdate {
    #[schemars(description = "Unique identifier for the todo item.")]
    pub id: String,
    #[schemars(description = "Non-empty description of the todo item.")]
    pub content: String,
    #[serde(default)]
    #[schemars(
        description = "Status of the todo item: pending (default), in_progress, completed, or cancelled."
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

pub fn apply_todos(state: &mut TodoState, updates: &[TodoUpdate]) -> Result<(), String> {
    if updates.len() > MAX_TODO_ITEMS {
        return Err(format!(
            "Too many todo items ({}); maximum is {MAX_TODO_ITEMS}. Keep the task list concise and outcome-oriented.",
            updates.len()
        ));
    }
    for update in updates {
        if update.id.trim().is_empty() {
            return Err("Todo item ID must not be empty.".into());
        }
        if update.content.trim().is_empty() {
            return Err(format!(
                "Todo item \"{}\" must have non-empty content.",
                update.id
            ));
        }
    }
    if let Some(id) = duplicate_id(updates) {
        return Err(format!(
            "Duplicate todo ID in request: \"{id}\". Each todo item must have a unique ID."
        ));
    }
    replace_items(state, updates);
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

pub fn format_tool_result(before: &[TodoItem], after: &[TodoItem]) -> String {
    if before.is_empty() && after.is_empty() {
        return "No tasks currently tracked.".to_string();
    }
    let sentence = change_sentence(before, after);
    if after.is_empty() {
        return format!("{sentence}\n{}", format_prompt(after));
    }
    format!(
        "{sentence}\n{}\n\n{}",
        status_line(after),
        format_prompt(after)
    )
}

fn change_sentence(before: &[TodoItem], after: &[TodoItem]) -> String {
    if !before.is_empty() && after.is_empty() {
        return "Cleared all tasks.".to_string();
    }
    if before.is_empty() {
        if let Some(started) = first_with_status(after, TodoStatus::InProgress) {
            return format!(
                "Created {} tasks, starting \"{}\".",
                after.len(),
                flatten_task_name(&started.content)
            );
        }
        return format!("Created {} tasks.", after.len());
    }
    if before == after {
        return "Todo list unchanged.".to_string();
    }

    let done = count_status(after, TodoStatus::Completed);
    let total = after.len();
    let newly_completed = count_matching(after, |item| newly_completed(before, item));
    let started = first_newly_started(before, after);
    if newly_completed > 0 {
        if let Some(started) = started {
            return format!(
                "{done}/{total} · completed {newly_completed}, starting \"{}\".",
                flatten_task_name(&started.content)
            );
        }
        if after
            .iter()
            .all(|item| item.status == TodoStatus::Completed)
        {
            return format!("{done}/{total} · completed all.");
        }
        return format!("{done}/{total} · completed {newly_completed}.");
    }
    if let Some(started) = started {
        return format!(
            "{done}/{total} · starting \"{}\".",
            flatten_task_name(&started.content)
        );
    }
    let newly_cancelled = count_matching(after, |item| newly_cancelled(before, item));
    if newly_cancelled > 0 {
        return format!("{done}/{total} · cancelled {newly_cancelled}.");
    }
    format!("{done}/{total} · updated.")
}

fn status_line(items: &[TodoItem]) -> String {
    let pending = count_status(items, TodoStatus::Pending);
    let in_progress = count_status(items, TodoStatus::InProgress);
    let completed = count_status(items, TodoStatus::Completed);
    let cancelled = count_status(items, TodoStatus::Cancelled);
    format!(
        "Status: {pending} pending, {in_progress} in progress, {completed} completed, {cancelled} cancelled."
    )
}

fn flatten_task_name(content: &str) -> String {
    let mut flat = String::with_capacity(content.len());
    for ch in content.chars() {
        if ch == '\n' || ch == '\t' {
            flat.push(' ');
        } else {
            flat.push(ch);
        }
    }
    flat
}

fn count_status(items: &[TodoItem], status: TodoStatus) -> usize {
    items.iter().filter(|item| item.status == status).count()
}

fn count_matching(items: &[TodoItem], mut pred: impl FnMut(&TodoItem) -> bool) -> usize {
    items.iter().filter(|item| pred(item)).count()
}

fn first_with_status(items: &[TodoItem], status: TodoStatus) -> Option<&TodoItem> {
    items.iter().find(|item| item.status == status)
}

fn first_newly_started<'a>(before: &[TodoItem], after: &'a [TodoItem]) -> Option<&'a TodoItem> {
    after.iter().find(|item| newly_started(before, item))
}

fn item_before<'a>(before: &'a [TodoItem], id: &str) -> Option<&'a TodoItem> {
    before.iter().find(|item| item.id == id)
}

fn newly_completed(before: &[TodoItem], item: &TodoItem) -> bool {
    if item.status != TodoStatus::Completed {
        return false;
    }
    match item_before(before, &item.id) {
        Some(prior) => prior.status != TodoStatus::Completed,
        None => false,
    }
}

fn newly_started(before: &[TodoItem], item: &TodoItem) -> bool {
    if item.status != TodoStatus::InProgress {
        return false;
    }
    match item_before(before, &item.id) {
        Some(prior) => prior.status != TodoStatus::InProgress,
        None => true,
    }
}

fn newly_cancelled(before: &[TodoItem], item: &TodoItem) -> bool {
    if item.status != TodoStatus::Cancelled {
        return false;
    }
    match item_before(before, &item.id) {
        Some(prior) => prior.status != TodoStatus::Cancelled,
        None => false,
    }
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

fn replace_items(state: &mut TodoState, updates: &[TodoUpdate]) {
    state.items.clear();
    for update in updates {
        state.items.push(new_item(update));
    }
}

fn new_item(update: &TodoUpdate) -> TodoItem {
    TodoItem {
        content: update.content.clone(),
        id: update.id.clone(),
        status: update.status.unwrap_or(TodoStatus::Pending),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TodoWriteArgs {
    #[schemars(
        description = "Complete replacement todo list (at most 20 items; pass [] to clear)."
    )]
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

    fn search_hint(&self) -> &'static str {
        "todo checklist tasks plan progress"
    }

    fn description(&self) -> &'static str {
        "Track progress on complex, multi-step work or when the user requests a task list.\n\n\
         Each call replaces the entire list (at most 20 items; pass [] to clear). \
         Skip for simple questions and routine lookups. Verify before marking complete."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let mut schema = crate::schema::generate_schema::<Self::Args>();
        if let Some(todos) = schema
            .get_mut("properties")
            .and_then(|p| p.get_mut("todos"))
            .and_then(serde_json::Value::as_object_mut)
        {
            todos.insert("maxItems".to_string(), serde_json::json!(MAX_TODO_ITEMS));
        }
        schema
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let mut state = self.todos.lock().expect("todos");
        let before = state.items().to_vec();
        match apply_todos(&mut state, &args.todos) {
            Ok(()) => {
                let prompt = format_tool_result(&before, state.items());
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

    fn upd(id: &str, content: &str, status: Option<TodoStatus>) -> TodoUpdate {
        TodoUpdate {
            id: id.into(),
            content: content.into(),
            status,
        }
    }

    #[test]
    fn todo_write_replaces_entire_list_and_clears() {
        let mut state = TodoState::default();
        apply_todos(
            &mut state,
            &[
                upd("b", "second", Some(TodoStatus::Pending)),
                upd("a", "first", None),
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
        apply_todos(&mut state, &[upd("c", "only", Some(TodoStatus::Completed))]).unwrap();
        assert_eq!(state.items(), &[item("c", "only", TodoStatus::Completed)]);
        apply_todos(&mut state, &[]).unwrap();
        assert!(state.items().is_empty());
    }

    #[test]
    fn todo_write_rejects_blank_id_or_content_and_too_many_items() {
        let mut state = TodoState::default();
        apply_todos(&mut state, &[upd("a", "read", None)]).unwrap();

        let blank_id = apply_todos(&mut state, &[upd("  ", "text", None)]).unwrap_err();
        assert_eq!(blank_id, "Todo item ID must not be empty.");

        let blank_content = apply_todos(&mut state, &[upd("a", "   ", None)]).unwrap_err();
        assert!(blank_content.contains("must have non-empty content"));

        let max_items: Vec<TodoUpdate> = (0..MAX_TODO_ITEMS)
            .map(|i| upd(&format!("id-{i}"), &format!("task {i}"), None))
            .collect();
        apply_todos(&mut state, &max_items).unwrap();
        assert_eq!(state.items().len(), MAX_TODO_ITEMS);

        let over_items: Vec<TodoUpdate> = (0..=MAX_TODO_ITEMS)
            .map(|i| upd(&format!("id-{i}"), &format!("task {i}"), None))
            .collect();
        let over_err = apply_todos(&mut state, &over_items).unwrap_err();
        assert!(over_err.contains("Too many todo items (21)"), "{over_err}");
        assert_eq!(state.items().len(), MAX_TODO_ITEMS);
    }

    #[test]
    fn todo_write_duplicate_id_leaves_state() {
        let mut state = TodoState::default();
        apply_todos(&mut state, &[upd("a", "read", None)]).unwrap();
        let error =
            apply_todos(&mut state, &[upd("b", "one", None), upd("b", "two", None)]).unwrap_err();
        assert_eq!(
            error,
            "Duplicate todo ID in request: \"b\". Each todo item must have a unique ID."
        );
        assert_eq!(state.items(), &[item("a", "read", TodoStatus::Pending)]);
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
    async fn todo_write_redacts_arguments_before_truncation() {
        let value = format!(
            "https://user:PRIVATE_MARKER{}@example.test",
            "x".repeat(600)
        );
        let result = ToolBridge::mvp()
            .call(
                ToolContext::new(std::env::temp_dir(), CancellationToken::new()),
                "todo_write",
                serde_json::json!({"todos":[{"id":"a","status":value}]}),
                "bad-status",
            )
            .await;
        assert!(!result.ok);
        assert!(result.prompt_text.contains("unknown variant"));
        assert!(!result.prompt_text.contains("PRIVATE_MARKER"));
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
        assert_eq!(
            ok.prompt_text,
            format_tool_result(&[], &[item("a", "read", TodoStatus::Pending)])
        );
        assert!(ok.display.is_none());

        let extra = bridge
            .call(
                ToolContext::new(cwd.clone(), CancellationToken::new()),
                "todo_write",
                serde_json::json!({"todos":[{"id":"a","content":"read"}],"note":true}),
                "c1b",
            )
            .await;
        assert!(!extra.ok, "unknown field 'note' must be rejected");
        assert!(
            extra.prompt_text.starts_with("invalid arguments:"),
            "{}",
            extra.prompt_text
        );

        let replaced = bridge
            .call(
                ToolContext::new(cwd.clone(), CancellationToken::new()),
                "todo_write",
                serde_json::json!({"todos":[{"id":"a","content":"read","status":"completed"}]}),
                "c2",
            )
            .await;
        assert_eq!(
            replaced.prompt_text,
            format_tool_result(
                &[item("a", "read", TodoStatus::Pending)],
                &[item("a", "read", TodoStatus::Completed)],
            )
        );
        assert_eq!(
            bridge.todo_items(),
            vec![item("a", "read", TodoStatus::Completed)]
        );

        let bad_merge = bridge
            .call(
                ToolContext::new(cwd.clone(), CancellationToken::new()),
                "todo_write",
                serde_json::json!({"merge": false, "todos": []}),
                "c3",
            )
            .await;
        assert!(!bad_merge.ok);
        assert!(
            bad_merge.prompt_text.starts_with("invalid arguments:"),
            "{}",
            bad_merge.prompt_text
        );
        assert_eq!(bad_merge.summary, "invalid arguments");
        assert_eq!(bridge.todo_items().len(), 1);

        let missing = bridge
            .call(
                ToolContext::new(cwd.clone(), CancellationToken::new()),
                "todo_write",
                serde_json::json!({}),
                "c4",
            )
            .await;
        assert!(
            missing.prompt_text.starts_with("invalid arguments:"),
            "{}",
            missing.prompt_text
        );
        let bad_status = bridge
            .call(
                ToolContext::new(cwd, CancellationToken::new()),
                "todo_write",
                serde_json::json!({"todos":[{"id":"a","content":"read","status":"done"}]}),
                "c5",
            )
            .await;
        assert!(
            bad_status.prompt_text.starts_with("invalid arguments:"),
            "{}",
            bad_status.prompt_text
        );
        assert_eq!(bridge.todo_items().len(), 1);

        let defs = bridge.tool_definitions();
        let spec = defs.iter().find(|spec| spec.name == "todo_write").unwrap();
        assert!(spec.description.contains("complex, multi-step work"));
        assert!(spec.description.contains("replaces the entire list"));
        assert!(spec.description.contains("Skip for simple questions"));
        assert!(!spec.description.contains("3+ steps"));
        assert_eq!(spec.parameters["additionalProperties"], false);
        assert!(!spec.parameters["properties"]
            .as_object()
            .unwrap()
            .contains_key("merge"));
        assert_eq!(spec.parameters["properties"]["todos"]["maxItems"], 20);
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
                serde_json::json!({"todos":[{"id":"b","content":"two"}]}),
                "c2",
            )
            .await;
        let first_list = first.todo_list.expect("first snapshot");
        let second_list = second.todo_list.expect("second snapshot");
        assert_eq!(
            first_list.items,
            vec![item("a", "one", TodoStatus::Pending)]
        );
        assert_eq!(
            first.prompt_text,
            format_tool_result(&[], &first_list.items)
        );
        assert!(first_list.generation < second_list.generation);
        assert_eq!(
            second_list.items,
            vec![item("b", "two", TodoStatus::Pending)]
        );
        assert_eq!(
            second.prompt_text,
            format_tool_result(&first_list.items, &second_list.items)
        );
        assert!(!first.prompt_text.contains("two"));
    }

    #[test]
    fn format_tool_result_clears_a_non_empty_list() {
        let before = vec![item("a", "read", TodoStatus::Pending)];
        assert_eq!(
            format_tool_result(&before, &[]),
            "Cleared all tasks.\nNo tasks currently tracked."
        );
    }

    #[test]
    fn format_tool_result_creates_tasks_and_quotes_the_first_in_progress() {
        let after = vec![
            item("a", "read", TodoStatus::Pending),
            item("b", "paint", TodoStatus::InProgress),
        ];
        assert_eq!(
            format_tool_result(&[], &after),
            "Created 2 tasks, starting \"paint\".\nStatus: 1 pending, 1 in progress, 0 completed, 0 cancelled.\n\n- [pending] a: read\n- [in_progress] b: paint\n"
        );
    }

    #[test]
    fn format_tool_result_flattens_newlines_and_tabs_only_in_the_quoted_name() {
        let after = vec![item("b", "paint\nthe\twall", TodoStatus::InProgress)];
        assert_eq!(
            format_tool_result(&[], &after),
            "Created 1 tasks, starting \"paint the wall\".\nStatus: 0 pending, 1 in progress, 0 completed, 0 cancelled.\n\n- [in_progress] b: paint\nthe\twall\n"
        );
    }

    #[test]
    fn format_tool_result_creates_tasks_without_in_progress() {
        let after = vec![
            item("a", "read", TodoStatus::Pending),
            item("b", "done", TodoStatus::Completed),
            item("c", "drop", TodoStatus::Cancelled),
        ];
        assert_eq!(
            format_tool_result(&[], &after),
            "Created 3 tasks.\nStatus: 1 pending, 0 in progress, 1 completed, 1 cancelled.\n\n- [pending] a: read\n- [completed] b: done\n- [cancelled] c: drop\n"
        );
    }

    #[test]
    fn format_tool_result_both_empty_is_only_the_empty_prompt() {
        assert_eq!(format_tool_result(&[], &[]), "No tasks currently tracked.");
    }

    #[test]
    fn format_tool_result_unchanged_list_keeps_the_checklist() {
        let items = vec![
            item("a", "read", TodoStatus::Pending),
            item("b", "paint", TodoStatus::InProgress),
            item("c", "done", TodoStatus::Completed),
            item("d", "drop", TodoStatus::Cancelled),
        ];
        assert_eq!(
            format_tool_result(&items, &items),
            "Todo list unchanged.\nStatus: 1 pending, 1 in progress, 1 completed, 1 cancelled.\n\n- [pending] a: read\n- [in_progress] b: paint\n- [completed] c: done\n- [cancelled] d: drop\n"
        );
    }

    #[test]
    fn format_tool_result_completed_and_started_quotes_the_newly_started_item() {
        let before = vec![
            item("old", "stay", TodoStatus::InProgress),
            item("a", "one", TodoStatus::Pending),
            item("b", "two", TodoStatus::Pending),
            item("c", "next", TodoStatus::Pending),
        ];
        let after = vec![
            item("old", "stay", TodoStatus::InProgress),
            item("a", "one", TodoStatus::Completed),
            item("b", "two", TodoStatus::Completed),
            item("c", "next", TodoStatus::InProgress),
        ];
        assert_eq!(
            format_tool_result(&before, &after),
            "2/4 · completed 2, starting \"next\".\nStatus: 0 pending, 2 in progress, 2 completed, 0 cancelled.\n\n- [in_progress] old: stay\n- [completed] a: one\n- [completed] b: two\n- [in_progress] c: next\n"
        );
    }

    #[test]
    fn format_tool_result_completed_all_when_every_item_is_completed() {
        let before = vec![
            item("a", "one", TodoStatus::Pending),
            item("b", "two", TodoStatus::Completed),
        ];
        let after = vec![
            item("a", "one", TodoStatus::Completed),
            item("b", "two", TodoStatus::Completed),
        ];
        assert_eq!(
            format_tool_result(&before, &after),
            "2/2 · completed all.\nStatus: 0 pending, 0 in progress, 2 completed, 0 cancelled.\n\n- [completed] a: one\n- [completed] b: two\n"
        );
    }

    #[test]
    fn format_tool_result_completed_count_is_only_the_newly_completed() {
        let before = vec![
            item("a", "one", TodoStatus::Pending),
            item("b", "two", TodoStatus::Completed),
            item("c", "three", TodoStatus::Pending),
        ];
        let after = vec![
            item("a", "one", TodoStatus::Completed),
            item("b", "two", TodoStatus::Completed),
            item("c", "three", TodoStatus::Pending),
        ];
        assert_eq!(
            format_tool_result(&before, &after),
            "2/3 · completed 1.\nStatus: 1 pending, 0 in progress, 2 completed, 0 cancelled.\n\n- [completed] a: one\n- [completed] b: two\n- [pending] c: three\n"
        );
    }

    #[test]
    fn format_tool_result_starting_quotes_a_later_new_item() {
        let before = vec![
            item("a", "old", TodoStatus::InProgress),
            item("b", "next", TodoStatus::Pending),
        ];
        let after = vec![
            item("a", "old", TodoStatus::InProgress),
            item("b", "next", TodoStatus::InProgress),
        ];
        assert_eq!(
            format_tool_result(&before, &after),
            "0/2 · starting \"next\".\nStatus: 0 pending, 2 in progress, 0 completed, 0 cancelled.\n\n- [in_progress] a: old\n- [in_progress] b: next\n"
        );
    }

    #[test]
    fn format_tool_result_cancelled_count_ignores_items_already_cancelled() {
        let before = vec![
            item("a", "drop", TodoStatus::Pending),
            item("b", "keep", TodoStatus::Completed),
            item("c", "also", TodoStatus::Pending),
        ];
        let after = vec![
            item("a", "drop", TodoStatus::Cancelled),
            item("b", "keep", TodoStatus::Completed),
            item("c", "also", TodoStatus::Cancelled),
        ];
        assert_eq!(
            format_tool_result(&before, &after),
            "1/3 · cancelled 2.\nStatus: 0 pending, 0 in progress, 1 completed, 2 cancelled.\n\n- [cancelled] a: drop\n- [completed] b: keep\n- [cancelled] c: also\n"
        );
    }

    #[test]
    fn format_tool_result_updated_for_new_completed_content_edit_and_reorder() {
        let before = vec![
            item("a", "read", TodoStatus::Pending),
            item("b", "paint", TodoStatus::Pending),
        ];
        let appended = vec![
            item("a", "read", TodoStatus::Pending),
            item("b", "paint", TodoStatus::Pending),
            item("c", "done already", TodoStatus::Completed),
        ];
        assert_eq!(
            format_tool_result(&before, &appended),
            "1/3 · updated.\nStatus: 2 pending, 0 in progress, 1 completed, 0 cancelled.\n\n- [pending] a: read\n- [pending] b: paint\n- [completed] c: done already\n"
        );

        let edited = vec![
            item("a", "write", TodoStatus::Pending),
            item("b", "paint", TodoStatus::Pending),
        ];
        assert_eq!(
            format_tool_result(&before, &edited),
            "0/2 · updated.\nStatus: 2 pending, 0 in progress, 0 completed, 0 cancelled.\n\n- [pending] a: write\n- [pending] b: paint\n"
        );

        let reordered = vec![
            item("b", "paint", TodoStatus::Pending),
            item("a", "read", TodoStatus::Pending),
        ];
        assert_eq!(
            format_tool_result(&before, &reordered),
            "0/2 · updated.\nStatus: 2 pending, 0 in progress, 0 completed, 0 cancelled.\n\n- [pending] b: paint\n- [pending] a: read\n"
        );
    }
}
