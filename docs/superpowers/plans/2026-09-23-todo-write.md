# `todo_write` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add the builtin `todo_write` tool and show its current list above the composer.

**Architecture:** `TodoState` lives on `ToolBridge` behind a mutex. `todo_write` merges or replaces that list and returns the Grok summary as `prompt_text` with the short summary `todos`. A successful call emits `SessionEvent::TodosUpdated` before `ToolFinished`. The transcript never grows a card for this tool. The TUI keeps the latest `items` and paints them between the status row and the queue list. `/new`, `/clear`, and `/resume` clear that pane; `/rewind` and compaction leave it.

**Tech Stack:** Rust, existing `Tool` / schemars / ratatui. No new crates.

**Spec:** [2026-09-23-todo-write-design.md](../specs/2026-09-23-todo-write-design.md). Read it before coding. Its §§3–6 are the behavior source of truth and §7 names the tests.

## Global Constraints

- Tool name is `todo_write`. Append it after `kill_task` in `AgentDefinition::builtin().tools`. `load_skill` stays conditional.
- Description text, including the blank line and the em dash:

```text
Create and manage a structured task list. The user sees this list live — it is your primary way to show progress.

Use for any task with 3+ steps. Skip for trivial single-step work.
```

- `merge` defaults to `true`. `todos` is required. Each item requires `id` and may omit `content` and `status`. Status values are `pending`, `in_progress`, `completed`, `cancelled`. Unknown JSON fields are ignored. `merge: null`, a missing `todos`, a bad `status`, or a non-bool `merge` is the existing `invalid arguments` result and does not change the list.
- Empty `content` is `None` or `""`. Whitespace-only content counts as content. An empty `id` is a normal id.
- Duplicate ids in one request fail before any change. `prompt_text` and the short summary are both `Duplicate todo ID in request: "{id}". Each todo item must have a unique ID.` `{id}` is the first repeated id.
- Effective merge is true when `merge` is true, or when the list is non-empty, `todos` is non-empty, and every item has no content and an id that already exists. Explicit `merge: false` still merges in that second case.
- Merge keeps an existing item in place. New ids append. Replace clears, then inserts in request order. Missing content uses the id. Missing status on a new or replaced item is `pending`.
- `merge: true` with `todos: []` leaves the list. `merge: false` with `todos: []` clears it.
- Empty `prompt_text` is `No tasks currently tracked.` with no trailing newline. Otherwise each line is `- [{status}] {id}: {content}` and ends with `\n`. Content is not escaped.
- The start summary and the successful result summary are the word `todos`. The status line while running is `Running todos…`. While arguments stream, the label is `Updating todos…`. `tool_label("todo_write")` is `Todos`.
- Success emits `SessionEvent::TodosUpdated { items, prompt_text }` before that call's `ToolFinished`. Failure, permission denial, and cancel-before-write do not emit it. `items` is the full list after the call. `prompt_text` is what the model receives.
- The list is not written to a file and is not restored from jsonl. `replace_items` does not clear the pane. `apply_replaced_session_to_view` does. Rewind keeps the latest pane.
- The pane is a rounded card painted from `todo_palette(theme)`. The title sits on the top border: `≡ Todos {completed}/{total} done`. `Todos` uses `header_title` (Oscura `BRANCH`, not white). A narrow width shortens `Todos` before the progress text, and the corners stay intact. At most 5 tasks are visible; the mouse wheel over the card scrolls the rest. Completed rows are `DIM` with `✔` and no strikethrough. In progress stays `TODO_IN_PROGRESS` and bold. A new theme adds a `todo_palette` arm. The card does not take focus. An empty list draws nothing. Ctrl+T toggles the card: hidden passes 0 rows, keeps items and scroll, and stays hidden across later snapshots and across `/new`, `/clear`, and `/resume`. Help text is `hide or show the todo list`.
- Icons and colors: pending `□` with `FG` icon and text; in progress `▶` with `#A78BFA` bold icon and text; completed `✔` with `DIM` struck-through icon and text; cancelled `✗` with `DIM` struck-through icon and text. Inside the card the prefix is one space, the icon, and one space. Newlines and tabs in content become spaces. Clip by display columns and end a clipped body with `…`.
- Visible item rows are `min(len, 6)`. More than 6 items: first 5 rows, then a `DIM` row ` … {len - 5} more`. Card height adds 3 for the top border, header, and bottom border. On a short terminal, shrink this band to 0 before shrinking `queue_list`. If the allocated height is shorter than the desired rows, paint the prefix of those desired rows.
- Do not insert a transcript entry for `todo_write`. `ToolCallPrepared` and `ToolStarted` still finish the live assistant and the live thought. Replay of a `todo_write` tool result does not create a card and does not fill the pane.
- `-p` still prints `todo_write: todos` and `todo_write ok` / `todo_write failed`. On `TodosUpdated`, write `prompt_text` to stderr and add a newline when it does not already end with one. On a failed `todo_write`, write the error preview the same way.
- One cargo invocation per step, one filter. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. Never `cargo test --workspace`. Never `cargo test --bin nanobuild`. Library TUI tests use `cargo test -p nanobuild --lib --offline -- <filter>`.
- If cargo reports a stale `shell` rlib, touch a file already being edited and rerun the same command. Do not commit a whitespace-only touch.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer.
- rustc 1.85: name closure types when inference fails, and name lifetimes on returned spans.

## File map

| File | Responsibility |
| --- | --- |
| `crates/tools/src/implementations/todo.rs` | State, merge/replace, prompt text, `TodoWriteTool` |
| `crates/tools/src/implementations/mod.rs` | Module declaration |
| `crates/tools/src/lib.rs` | Re-export `TodoItem` and `TodoStatus` |
| `crates/tools/src/bridge.rs` | Own the mutex and register the tool |
| `crates/tools/src/permission.rs` | Auto-allow |
| `crates/tools/src/preview.rs` | Start summary `todos` |
| `crates/agent/src/config.rs` | Builtin tool list |
| `crates/agent/tests/prompt.rs` | Nine builtin names and the description budget |
| `crates/shell/src/session/events.rs` | `TodosUpdated` |
| `crates/shell/src/session/tool_calls.rs` | Emit the event before `ToolFinished` |
| `crates/shell/tests/todo_write.rs` | Two calls share state; failure emits nothing |
| `crates/nanobuild/src/headless.rs` | Print `prompt_text` and the failure body |
| `crates/nanobuild/src/tui/transcript.rs` | Skip cards, close the live caret, skip replay |
| `crates/nanobuild/src/tui/turn_status.rs` | `Updating todos…` and the new event arm |
| `crates/nanobuild/src/tui/render.rs` | `tool_label` |
| `crates/nanobuild/src/tui/todo_list.rs` | Row layout and colors |
| `crates/nanobuild/src/tui/card.rs` | Band between status and queue |
| `crates/nanobuild/src/tui/app.rs` | Store items, paint, ignore clicks |
| `crates/nanobuild/src/tui/mod.rs` | Module |
| `crates/nanobuild/src/ui/session_view.rs` | `clear_todos` default |
| `crates/nanobuild/src/session_ui/session_ops.rs` | Clear on session replace |
| `crates/nanobuild/tests/skills_cli.rs` | Builtin count 9 |
| `crates/shell/tests/extensions_e2e.rs` | Builtin count 9 |
| `crates/nanobuild/src/tui/overlays/permission.rs` | New layout field |

Do not add another display variant, a compaction reminder, or a file on disk. Ctrl+T only toggles the existing card.

---

### Task 1: Merge and replace the list

**Files:**
- Create: `crates/tools/src/implementations/todo.rs`
- Modify: `crates/tools/src/implementations/mod.rs`
- Test: `crates/tools/src/implementations/todo.rs` (`mod tests`)

**Interfaces:**
- Consumes: nothing
- Produces:
  - `TodoStatus::{Pending, InProgress, Completed, Cancelled}` with `as_str(self) -> &'static str`
  - `TodoItem { id: String, content: String, status: TodoStatus }`
  - `TodoUpdate { id: String, content: Option<String>, status: Option<TodoStatus> }`
  - `TodoState` with `items(&self) -> &[TodoItem]` and `Default`
  - `apply_todos(state: &mut TodoState, merge: bool, updates: &[TodoUpdate]) -> Result<(), String>`
  - `format_prompt(items: &[TodoItem]) -> String`

- [ ] **Step 1: Write the failing tests**

Add `pub mod todo;` to `crates/tools/src/implementations/mod.rs`. Put this module at the bottom of the new file. It will not compile until Step 3.

```rust
#[cfg(test)]
mod tests {
    use super::*;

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
        apply_todos(&mut state, false, &[upd("c", Some("only"), Some(TodoStatus::Completed))]).unwrap();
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
        apply_todos(&mut state, true, &[upd("a", None, Some(TodoStatus::Completed))]).unwrap();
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
        apply_todos(&mut state, false, &[upd("a", None, Some(TodoStatus::Completed))]).unwrap();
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

        apply_todos(&mut state, false, &[upd("b", None, Some(TodoStatus::Pending))]).unwrap();
        assert_eq!(state.items(), &[item("b", "b", TodoStatus::Pending)]);
    }

    #[test]
    fn todo_write_duplicate_id_leaves_state() {
        let mut state = TodoState::default();
        apply_todos(&mut state, false, &[upd("a", Some("read"), None)]).unwrap();
        let error = apply_todos(
            &mut state,
            true,
            &[
                upd("b", Some("one"), None),
                upd("b", Some("two"), None),
            ],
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
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p tools --offline --lib todo_write_replace_orders_then_clears`

Expected: FAIL to compile because `apply_todos` is missing.

- [ ] **Step 3: Write the implementation**

```rust
use std::collections::HashSet;

use schemars::JsonSchema;
use serde::Deserialize;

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TodoState {
    items: Vec<TodoItem>,
}

impl TodoState {
    pub fn items(&self) -> &[TodoItem] {
        &self.items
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
```

- [ ] **Step 4: Run the tests to verify they pass**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p tools --offline --lib todo_write_`

Expected: PASS, 9 tests.

- [ ] **Step 5: Commit**

```bash
git add crates/tools/src/implementations/todo.rs crates/tools/src/implementations/mod.rs
git commit -m "feat: merge and replace the todo list"
```

### Task 2: Register `todo_write`

**Files:**
- Modify: `crates/tools/src/implementations/todo.rs` (add `TodoWriteTool`)
- Modify: `crates/tools/src/lib.rs`
- Modify: `crates/tools/src/bridge.rs`
- Modify: `crates/tools/src/permission.rs`
- Modify: `crates/tools/src/preview.rs`
- Modify: `crates/agent/src/config.rs`
- Modify: `crates/agent/tests/prompt.rs`
- Modify: `crates/nanobuild/tests/skills_cli.rs`
- Modify: `crates/shell/tests/extensions_e2e.rs`
- Test: `crates/tools/src/implementations/todo.rs`

**Interfaces:**
- Consumes: `apply_todos`, `format_prompt`, `TodoState`, `TodoUpdate`, `TodoItem`, `TodoStatus`
- Produces:
  - `TodoWriteArgs { merge: bool, todos: Vec<TodoUpdate> }` with `merge` defaulting to `true`
  - `TodoWriteTool { todos: Arc<Mutex<TodoState>> }`
  - `ToolBridge.todos: Arc<Mutex<TodoState>>`
  - `ToolBridge::todo_items(&self) -> Vec<TodoItem>`
  - `tools::TodoItem` and `tools::TodoStatus` re-exported from `crates/tools/src/lib.rs`
  - `history_summary` returns `Some("todos")` for `todo_write`
  - `is_auto_allow("todo_write")` is true

- [ ] **Step 1: Write the failing registration tests**

Append to the test module:

```rust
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
```

Add these imports to the existing test module: `use crate::{is_auto_allow, ToolBridge, ToolContext};` and `use tokio_util::sync::CancellationToken;`. `bad` and `missing` clone `cwd`. `bad_status` takes the last owned `cwd`.

Update the existing counts:

- `crates/agent/tests/prompt.rs`: append `"todo_write"` after `"kill_task"` and change `tool_definitions().len()` from 8 to 9.
- `crates/nanobuild/tests/skills_cli.rs`: change the four `assert_eq!(handle.tool_definitions().len(), 8)` sites to 9. Change `len() > 8` in `model_invocable_skill_registers_load_skill` to `len() > 9`.
- `crates/shell/tests/extensions_e2e.rs`: change `BUILTIN_TOOLS` to `[&str; 9]` and add `"todo_write"`. Change the three `len(), 8` assertions in `a1_no_mcp_no_model_skill_keeps_eight_tools_and_resumes` to 9.

- [ ] **Step 2: Run a registration test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p tools --offline --lib todo_write_tool_shares_bridge_state_and_rejects_bad_args`

Expected: FAIL because `todo_write` is not registered.

- [ ] **Step 3: Register the tool**

In `todo.rs`, add the tool. Description is the exact string from Global Constraints.

```rust
fn default_merge() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TodoWriteArgs {
    #[serde(default = "default_merge")]
    #[schemars(description = "Optional. When true (default), merges the provided todos into the existing list by id — send only the items you are changing, and to flip status without changing content send just id + status. When false, the provided todos replace the existing list.")]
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
            Ok(()) => ToolRunResult::new(true, format_prompt(state.items()), "todos"),
            Err(message) => ToolRunResult::new(false, message.clone(), message),
        }
    }
}
```

`ToolBridge::new` stores `todos: Arc::new(Mutex::new(TodoState::default()))`. Add:

```rust
pub fn todo_items(&self) -> Vec<TodoItem> {
    self.todos.lock().expect("todos").items().to_vec()
}
```

`ToolBridge::mvp` registers `TodoWriteTool { todos: b.todos.clone() }` after `KillTaskTool`.

`AUTO_ALLOW_TOOLS` gains `"todo_write"` after `"load_skill"`.

`history_summary` returns `Some("todos".to_string())` for `"todo_write"` before the `_ => None` arm.

`AgentDefinition::builtin` appends `"todo_write".into()` after `"kill_task"`.

Re-export from `crates/tools/src/lib.rs`:

```rust
pub use implementations::todo::{TodoItem, TodoStatus};
```

- [ ] **Step 4: Run the registration tests**

Run these one at a time. Expected: PASS.

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p tools --offline --lib todo_write_
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p agent --offline --test prompt builtin_tools_are_the_mvp_names
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p agent --offline --test prompt tool_descriptions_stay_small
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test extensions_e2e a1_no_mcp_no_model_skill_keeps_eight_tools_and_resumes
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test skills_cli no_skill_dir_keeps_eight_builtins_without_load_skill
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test skills_cli enabled_false_registers_neither_entry
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test skills_cli user_only_skill_does_not_register_load_skill
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test skills_cli reload_adds_and_removes_load_skill
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test skills_cli model_invocable_skill_registers_load_skill
```

- [ ] **Step 5: Commit**

```bash
git add crates/tools/src/implementations/todo.rs crates/tools/src/lib.rs crates/tools/src/bridge.rs crates/tools/src/permission.rs crates/tools/src/preview.rs crates/agent/src/config.rs crates/agent/tests/prompt.rs crates/nanobuild/tests/skills_cli.rs crates/shell/tests/extensions_e2e.rs
git commit -m "feat: register the todo_write tool"
```

### Task 3: Emit `TodosUpdated`

**Files:**
- Modify: `crates/shell/src/session/events.rs`
- Modify: `crates/shell/src/session/tool_calls.rs` (`Coordinator::finish_once`)
- Modify: `crates/nanobuild/src/tui/transcript.rs` (one ignore arm)
- Modify: `crates/nanobuild/src/tui/turn_status.rs` (one ignore arm)
- Create: `crates/shell/tests/todo_write.rs`

**Interfaces:**
- Consumes: `ToolBridge::todo_items`, `tools::TodoItem`
- Produces: `SessionEvent::TodosUpdated { items: Vec<tools::TodoItem>, prompt_text: String }` sent only when `slot.name == "todo_write"` and `executed.ok`, and sent before `SessionEvent::tool_finished` for that call

- [ ] **Step 1: Write the failing shell test**

Create `crates/shell/tests/todo_write.rs` with this harness, then the two tests below. `empty_policy` matches `tool_lifecycle.rs`.

```rust
use std::path::PathBuf;
use std::sync::Arc;

use chat::ChatStateHandle;
use protocol::{ApiBackend, ConversationItem, ProviderScope, ToolCall};
use sampler::scripted_handle;
use shell::session::tool_calls::{execute_tool_calls, ToolBatch};
use shell::{session_event_channel, SessionEvent, TurnCtx};
use tokio_util::sync::CancellationToken;
use tools::{
    AtomicPermission, BashEnforcement, PermissionPolicy, SessionPolicy, ToolBridge,
};

fn empty_policy() -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(&[]).unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

async fn turn_ctx(
    cwd: PathBuf,
    bridge: Arc<ToolBridge>,
) -> (TurnCtx, ChatStateHandle, shell::SessionEventReceiver) {
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let (events, rx) = session_event_channel();
    *bridge.shell_state().lock().expect("shell cwd") = tools::ShellState::new(cwd.clone());
    let ctx = TurnCtx {
        sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
        sampler,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat: chat.clone(),
        bridge,
        permission: Arc::new(AtomicPermission::allow_all()),
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "grok-4"),
        policy: empty_policy(),
        events,
        max_turns: None,
        rewind: Arc::new(shell::RewindState::new(cwd.join("session.jsonl"))),
        compact: shell::CompactPolicy::new(),
        cwd,
        extensions: shell::ExtensionOps::disabled(),
        cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
        inject_pause: TurnCtx::idle_inject_pause(),
    };
    (ctx, chat, rx)
}

async fn run(arguments: &str, id: &str, ctx: &TurnCtx, cancel: &CancellationToken) -> ToolBatch {
    let tools = ctx.bridge.snapshot();
    execute_tool_calls(
        vec![ToolCall {
            id: id.into(),
            name: "todo_write".into(),
            arguments: arguments.into(),
        }],
        ctx,
        cancel,
        &tools,
    )
    .await
}

#[tokio::test]
async fn todo_write_success_emits_snapshot_before_finish() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let (ctx, chat, mut rx) = turn_ctx(dir.path().to_path_buf(), bridge).await;
    let cancel = CancellationToken::new();
    let batch = run(
        r#"{"todos":[{"id":"a","content":"read"},{"id":"b","content":"paint"}]}"#,
        "c1",
        &ctx,
        &cancel,
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue));
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    let update = events.iter().find_map(|event| match event {
        SessionEvent::TodosUpdated { items, prompt_text } => Some((items, prompt_text)),
        _ => None,
    });
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolStarted { name, summary, .. }
            if name == "todo_write" && summary == "todos"
    )));
    let (items, prompt_text) = update.expect("TodosUpdated");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].id, "a");
    assert_eq!(prompt_text, "- [pending] a: read\n- [pending] b: paint\n");
    let update_at = events.iter().position(|event| matches!(event, SessionEvent::TodosUpdated { .. })).unwrap();
    let finish_at = events.iter().position(|event| matches!(event, SessionEvent::ToolFinished { call_id, .. } if call_id == "c1")).unwrap();
    assert!(update_at < finish_at);

    let second = run(
        r#"{"todos":[{"id":"a","status":"in_progress"}]}"#,
        "c2",
        &ctx,
        &cancel,
    )
    .await;
    assert!(matches!(second, ToolBatch::Continue));
    assert_eq!(ctx.bridge.todo_items()[0].status, tools::TodoStatus::InProgress);
    assert_eq!(ctx.bridge.todo_items()[0].content, "read");

    let stored = chat.items().await.unwrap();
    let bodies: Vec<_> = stored.iter().filter_map(|item| match item {
        ConversationItem::ToolResult(result) => Some(result.content.clone()),
        _ => None,
    }).collect();
    assert_eq!(bodies[0], "- [pending] a: read\n- [pending] b: paint\n");
}

#[tokio::test]
async fn todo_write_duplicate_does_not_emit_or_change_state() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let (ctx, _chat, mut rx) = turn_ctx(dir.path().to_path_buf(), bridge).await;
    let cancel = CancellationToken::new();
    run(r#"{"todos":[{"id":"a","content":"read"}]}"#, "c1", &ctx, &cancel).await;
    while rx.try_recv().is_ok() {}
    let batch = run(
        r#"{"todos":[{"id":"b","content":"one"},{"id":"b","content":"two"}]}"#,
        "c2",
        &ctx,
        &cancel,
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue));
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert!(!events.iter().any(|event| matches!(event, SessionEvent::TodosUpdated { .. })));
    assert_eq!(ctx.bridge.todo_items().len(), 1);
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolFinished { ok: false, preview, .. }
            if preview.contains("Duplicate todo ID")
    )));
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test todo_write todo_write_success_emits_snapshot_before_finish`

Expected: FAIL because `TodosUpdated` does not exist.

- [ ] **Step 3: Emit the event**

Add the variant to `SessionEvent` after `ToolFinished`:

```rust
TodosUpdated {
    items: Vec<tools::TodoItem>,
    prompt_text: String,
},
```

In `Coordinator::finish_once`, before `tool_finished`:

```rust
if slot.name == "todo_write" && executed.ok {
    let _ = self.ctx.events.send(SessionEvent::TodosUpdated {
        items: self.ctx.bridge.todo_items(),
        prompt_text: executed.content.clone(),
    });
}
```

So the crate still compiles, add ignore arms now. Task 5 and Task 6 replace the transcript behavior; Task 4 prints the event.

In `transcript.rs` `apply_event`, add `SessionEvent::TodosUpdated { .. }` to the arm that already ignores `StreamStarted` and `Notice`.

In `turn_status.rs` the second `match event`, add `SessionEvent::TodosUpdated { .. }` to the arm that ends with `SessionEvent::Notice { .. } => {}`.

- [ ] **Step 4: Run the shell test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test todo_write todo_write_`

Expected: PASS, 2 tests.

Also run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib tool_finished_without_started_creates_terminal_card`

Expected: PASS. This only checks that the new match arm compiles and an unrelated card test still passes.

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/session/events.rs crates/shell/src/session/tool_calls.rs crates/shell/tests/todo_write.rs crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/turn_status.rs
git commit -m "feat: emit the current todo list after todo_write"
```

### Task 4: Print the list in `-p`

**Files:**
- Modify: `crates/nanobuild/src/headless.rs`
- Test: `crates/nanobuild/src/headless.rs` (`mod tests`)

**Interfaces:**
- Consumes: `SessionEvent::TodosUpdated`, `SessionEvent::ToolFinished`
- Produces: `write_headless_event(stderr: &mut impl Write, event: &SessionEvent) -> io::Result<bool>` where `true` means the turn ended

- [ ] **Step 1: Write the failing test**

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todo_write_headless_prints_prompt_and_failure_body() {
        let mut out = Vec::new();
        write_headless_event(
            &mut out,
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "todo_write".into(),
                summary: "todos".into(),
                display: None,
            },
        )
        .unwrap();
        write_headless_event(
            &mut out,
            &SessionEvent::TodosUpdated {
                items: Vec::new(),
                prompt_text: "No tasks currently tracked.".into(),
            },
        )
        .unwrap();
        write_headless_event(
            &mut out,
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "todo_write".into(),
                ok: true,
                outcome: protocol::InvocationOutcome::Succeeded,
                summary: "todos".into(),
                preview: "No tasks currently tracked.".into(),
                preview_truncated: false,
                display: None,
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "todo_write: todos\nNo tasks currently tracked.\ntodo_write ok\n"
        );

        let mut failed = Vec::new();
        write_headless_event(
            &mut failed,
            &SessionEvent::ToolFinished {
                call_id: "c2".into(),
                name: "todo_write".into(),
                ok: false,
                outcome: protocol::InvocationOutcome::Failed,
                summary: "bad".into(),
                preview: "Duplicate todo ID in request: \"b\". Each todo item must have a unique ID.".into(),
                preview_truncated: false,
                display: None,
            },
        )
        .unwrap();
        let text = String::from_utf8(failed).unwrap();
        assert!(text.starts_with("todo_write failed\nDuplicate todo ID"));
        assert!(text.ends_with('\n'));
    }
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib todo_write_headless_prints_prompt_and_failure_body`

Expected: FAIL because `write_headless_event` does not exist.

- [ ] **Step 3: Extract the writer**

Move the `match event` body in the headless loop into `write_headless_event`. `TurnEnded` and a `None` receive both end the loop: the function returns `Ok(true)` for `TurnEnded`; the loop still treats `None` as the end. For `TodosUpdated`, write `prompt_text` and append `\n` when `!prompt_text.ends_with('\n')`. For `ToolFinished` of `todo_write` with `ok == false`, after the `todo_write failed` line, write `preview` the same way. A successful `todo_write` does not print `preview` here; the body comes from `TodosUpdated`. Other tools stay on the existing one-line trace.

- [ ] **Step 4: Run the test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib todo_write_headless_prints_prompt_and_failure_body`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/headless.rs
git commit -m "feat: print todo_write results in headless mode"
```

### Task 5: Keep `todo_write` out of the transcript

**Files:**
- Modify: `crates/nanobuild/src/tui/transcript.rs`
- Test: `crates/nanobuild/src/tui/transcript.rs`

**Interfaces:**
- Consumes: `SessionEvent` tool variants and `ConversationItem::assistant` / `tool_result`
- Produces: no `TranscriptEntry::Tool` whose name is `todo_write`. Prepared and Started still call `finish_thought` and `finish_assistant`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn todo_write_does_not_insert_a_card_and_closes_live_assistant() {
    let mut t = TranscriptModel::default();
    t.apply_event(
        &SessionEvent::ReasoningDelta { text: "hmm".into() },
        now(),
        tick(),
    );
    t.apply_event(
        &SessionEvent::ToolCallPrepared {
            call_id: "c1".into(),
            name: "todo_write".into(),
            summary: "todos".into(),
            display: None,
        },
        now(),
        tick(),
    );
    assert!(t.entries().iter().all(|entry| !matches!(entry, TranscriptEntry::Tool { .. })));
    assert!(matches!(
        t.entries().last(),
        Some(TranscriptEntry::Thought { live: false, .. })
    ));
    t.apply_event(&SessionEvent::TextDelta { text: "working".into() }, now(), tick());
    t.apply_event(
        &SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "todo_write".into(),
            summary: "todos".into(),
            display: None,
        },
        now(),
        tick(),
    );
    assert!(t.entries().iter().all(|entry| !matches!(entry, TranscriptEntry::Tool { .. })));
    assert!(matches!(
        t.entries().last(),
        Some(TranscriptEntry::Assistant { live: false, .. })
    ));
    t.apply_event(
        &SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "todo_write".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "todos".into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        },
        now(),
        tick(),
    );
    assert!(t.entries().iter().all(|entry| !matches!(entry, TranscriptEntry::Tool { .. })));
}

#[test]
fn todo_write_between_reads_leaves_them_adjacent() {
    let mut t = TranscriptModel::default();
    for (id, name) in [("r1", "read_file"), ("c1", "todo_write"), ("r2", "read_file")] {
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: id.into(),
                name: name.into(),
                summary: name.into(),
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: id.into(),
                name: name.into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: name.into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
    }
    let names: Vec<_> = t.entries().iter().filter_map(|entry| match entry {
        TranscriptEntry::Tool { name, .. } => Some(name.as_str()),
        _ => None,
    }).collect();
    assert_eq!(names, ["read_file", "read_file"]);
}

#[test]
fn todo_write_replay_skips_the_card() {
    let mut t = TranscriptModel::default();
    t.replace_items(&[
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "todo_write".into(),
                arguments: r#"{"todos":[]}"#.into(),
            }],
        ),
        ConversationItem::tool_result("c1", "No tasks currently tracked."),
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c2".into(),
                name: "read_file".into(),
                arguments: r#"{"target_file":"a.rs"}"#.into(),
            }],
        ),
        ConversationItem::tool_result("c2", "fn main() {}"),
    ]);
    assert!(t.entries().iter().all(|entry| !matches!(
        entry,
        TranscriptEntry::Tool { name, .. } if name == "todo_write"
    )));
    assert!(t.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::Tool { name, .. } if name == "read_file"
    )));
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib todo_write_does_not_insert_a_card_and_closes_live_assistant`

Expected: FAIL because a tool card is inserted.

- [ ] **Step 3: Skip the card**

In `apply_event`, the `ToolCallPrepared | ToolStarted` arm still calls `finish_thought` and `finish_assistant`. When `name == "todo_write"`, return after those two calls and do not call `tool_started`. The `ToolFinished` arm returns immediately when `name == "todo_write"`. The `ToolOutputDelta` arm returns immediately when `name == "todo_write"`.

In `replace_items`, before pushing a tool entry for an assistant tool call, `continue` when `call.name == "todo_write"`.

- [ ] **Step 4: Run the tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib todo_write_`

Expected: PASS for `todo_write_does_not_insert_a_card_and_closes_live_assistant`, `todo_write_between_reads_leaves_them_adjacent`, and `todo_write_replay_skips_the_card`. The headless test from Task 4 also matches this filter and must still pass.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/transcript.rs
git commit -m "feat: omit todo_write cards from the transcript"
```

### Task 6: Status label while arguments stream

**Files:**
- Modify: `crates/nanobuild/src/tui/turn_status.rs`
- Modify: `crates/nanobuild/src/tui/render.rs` (`tool_label`)
- Test: `crates/nanobuild/src/tui/turn_status.rs` and `crates/nanobuild/src/tui/render.rs`

**Interfaces:**
- Consumes: `writing_tool_label`, `tool_label`
- Produces: `writing_tool_label(Some("todo_write")) == "Updating todos…"` and `tool_label("todo_write") == "Todos"`

- [ ] **Step 1: Write the failing tests**

In `turn_status.rs` tests:

```rust
#[test]
fn todo_write_arguments_say_updating_todos() {
    assert_eq!(writing_tool_label(Some("todo_write")), "Updating todos…");
}
```

In `render.rs` next to `tool_label_bash_is_run`:

```rust
#[test]
fn tool_label_todo_write_is_todos() {
    assert_eq!(tool_label("todo_write"), "Todos");
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib todo_write_arguments_say_updating_todos`

Expected: FAIL with `Preparing todo write…`.

- [ ] **Step 3: Add the labels**

In `writing_tool_label`, before the generic `Some(name)` arm:

```rust
Some("todo_write") => "Updating todos…".to_string(),
```

In `tool_label`:

```rust
"todo_write" => "Todos",
```

- [ ] **Step 4: Run the tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib todo_write_arguments_say_updating_todos`

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib tool_label_todo_write_is_todos`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/turn_status.rs crates/nanobuild/src/tui/render.rs
git commit -m "feat: label todo_write while it is streaming"
```

### Task 7: Paint the list above the queue

**Files:**
- Create: `crates/nanobuild/src/tui/todo_list.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`
- Modify: `crates/nanobuild/src/tui/card.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/overlays/permission.rs`
- Modify: `crates/nanobuild/src/ui/session_view.rs`
- Modify: `crates/nanobuild/src/session_ui/session_ops.rs`
- Test: `todo_list.rs`, `card.rs`, `app.rs`, `session_ui/mod.rs`

**Interfaces:**
- Consumes: `tools::TodoItem`, `tools::TodoStatus`, `SessionEvent::TodosUpdated`, `DIM`, in-progress `#A78BFA`
- Produces:
  - `todo_list_rows(items: &[TodoItem]) -> u16`
  - `render_todo_list(items: &[TodoItem], width: usize) -> Vec<Line<'static>>`
  - `pub(crate) TuiView.todos: Vec<tools::TodoItem>` so `session_ui` can assert it. `app.rs` tests can read a private field; `session_ui` cannot.
  - `TuiView.todo_list_area: Rect`
  - `pub(crate) fn clear_todos(&mut self)` on `TuiView`. `SessionView::clear_todos` calls it.
  - `SessionView::clear_todos(&mut self)` with a default empty body
  - `LayoutRequest.todo_list_rows: u16`
  - `ScreenLayout.todo_list: Rect` between `status` and `queue_list`

- [ ] **Step 1: Write the failing row tests**

`crates/nanobuild/src/tui/todo_list.rs` does not exist yet. Create it with only the tests, and `pub mod todo_list;` in `tui/mod.rs`, so Step 2 fails on missing functions. The tests call `render_todo_list` and `todo_list_rows`.

```rust
#[cfg(test)]
mod tests {
    use super::{render_todo_list, todo_list_rows, IN_PROGRESS};
    use crate::tui::{DIM, FG};
    use ratatui::style::{Color, Modifier};
    use tools::{TodoItem, TodoStatus};
    use unicode_width::UnicodeWidthStr;

    fn item(content: &str, status: TodoStatus) -> TodoItem {
        TodoItem {
            id: "a".into(),
            content: content.into(),
            status,
        }
    }

    fn text_of(line: &ratatui::text::Line<'_>) -> String {
        line.spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn todo_rows_use_status_icons_and_colors() {
        let lines = render_todo_list(
            &[
                item("wait", TodoStatus::Pending),
                item("now", TodoStatus::InProgress),
                item("done", TodoStatus::Completed),
                item("drop", TodoStatus::Cancelled),
            ],
            40,
        );
        assert_eq!(todo_list_rows(&[]), 0);
        assert_eq!(lines.len(), 4);
        assert_eq!(text_of(&lines[0]), "  □ wait");
        assert_eq!(text_of(&lines[1]), "  ▶ now");
        assert_eq!(text_of(&lines[2]), "  ✔ done");
        assert_eq!(text_of(&lines[3]), "  ✗ drop");
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::Rgb(FG.0, FG.1, FG.2)));
        assert_eq!(lines[1].spans[0].style.fg, Some(Color::Rgb(IN_PROGRESS.0, IN_PROGRESS.1, IN_PROGRESS.2)));
        assert_eq!(lines[1].spans[0].style.fg, lines[1].spans[1].style.fg);
        assert!(lines[1].spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert!(lines[2].spans[1].style.add_modifier.contains(Modifier::CROSSED_OUT));
        assert_eq!(lines[2].spans[0].style.fg, Some(Color::Rgb(DIM.0, DIM.1, DIM.2)));
        assert!(lines[3].spans[1].style.add_modifier.contains(Modifier::CROSSED_OUT));
        assert_eq!(lines[3].spans[0].style.fg, Some(Color::Rgb(DIM.0, DIM.1, DIM.2)));
    }

    #[test]
    fn todo_rows_collapse_newlines_and_cap_at_six() {
        let mut items = Vec::new();
        for idx in 0..7 {
            items.push(TodoItem {
                id: idx.to_string(),
                content: format!("item {idx}"),
                status: TodoStatus::Pending,
            });
        }
        items[0].content = "one\ntwo".into();
        let lines = render_todo_list(&items, 40);
        assert_eq!(todo_list_rows(&items), 6);
        assert_eq!(lines.len(), 6);
        assert_eq!(text_of(&lines[0]), "  □ one two");
        assert_eq!(text_of(&lines[5]), "  … 2 more");
        assert_eq!(lines[5].spans[0].style.fg, Some(Color::Rgb(DIM.0, DIM.1, DIM.2)));
    }

    #[test]
    fn todo_rows_clip_to_the_width() {
        let lines = render_todo_list(&[item("abcdefghij", TodoStatus::Pending)], 8);
        let text = text_of(&lines[0]);
        assert!(text.ends_with('…'));
        assert!(UnicodeWidthStr::width(text.as_str()) <= 8);
    }
}
```

Span 0 is the prefix `  {icon} ` and span 1 is the body, except the more-line, which is one DIM span. A clipped prefix with no room for a body is one span. The width-8 test must still contain the icon or the ellipsis; do not require both spans.

- [ ] **Step 2: Run the row test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib todo_rows_use_status_icons_and_colors`

Expected: FAIL to compile because `render_todo_list` is missing.

- [ ] **Step 3: Render the rows**

Implement `todo_list_rows` as `0` when empty and `(len as u16).min(6)` otherwise.

`render_todo_list` returns nothing when empty. When `len <= 6`, one row per item. When `len > 6`, rows for `items[..5]` plus one DIM line `  … {len - 5} more`, clipped to `width` by display columns.

Each item row replaces `\n` and `\t` in `content` with a space. Prefix is `  {icon} ` colored with the icon color from Global Constraints. Body uses the text style from Global Constraints. If the prefix is wider than `width`, clip the prefix and omit the body. Otherwise clip the body so `prefix + body` fits, and if the body was clipped append `…` inside the body budget.

- [ ] **Step 4: Run the row tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib todo_rows_`

Expected: PASS, 3 tests.

- [ ] **Step 5: Write the failing layout and view tests**

In `card.rs` tests, extend `req()` with `todo_list_rows: 0`. Add:

```rust
#[test]
fn allocate_screen_places_todo_list_between_status_and_queue() {
    let mut r = req(80, 24);
    r.status = true;
    r.todo_list_rows = 2;
    r.queue_list_rows = 3;
    let screen = allocate_screen(r);
    assert_eq!(screen.todo_list.height, 2);
    assert_eq!(screen.todo_list.y, screen.status.bottom());
    assert_eq!(screen.queue_list.y, screen.todo_list.bottom());
    assert_eq!(screen.input.y, screen.queue_list.bottom());
}

#[test]
fn allocate_screen_shrinks_todo_list_before_queue() {
    // Height 10 has no vertical pad, so pack_h is 10. Header, status,
    // footer, a 3-row composer, and 3 queue rows already use 9, plus the
    // reserved transcript row. A 4-row todo band cannot fit, so it drops
    // to 0 while the queue stays at 3. Height 12 still leaves room for
    // 2 todo rows and does not prove the band yields first.
    let mut r = req(80, 10);
    r.status = true;
    r.todo_list_rows = 4;
    r.queue_list_rows = 3;
    r.input_content_rows = 1;
    let screen = allocate_screen(r);
    assert_eq!(screen.todo_list.height, 0);
    assert_eq!(screen.queue_list.height, 3);
}
```

Add `todo_list` to the `assert_inset` name list.

In `app.rs` tests:

```rust
#[test]
fn todo_list_paints_above_the_composer_and_ignores_clicks() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TodosUpdated {
        items: vec![tools::TodoItem {
            id: "a".into(),
            content: "read registry".into(),
            status: tools::TodoStatus::Pending,
        }],
        prompt_text: "- [pending] a: read registry\n".into(),
    });
    v.draw().unwrap();
    assert!(buffer_has(&v, "read registry"));
    let y = (0..v.height)
        .find(|y| buffer_row(&v, *y).contains("read registry"))
        .unwrap();
    v.handle_crossterm(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 4,
        row: y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(matches!(v.focus, Focus::Input));
    assert!(v.selection.is_none());
    assert!(v.text_selection.is_none());
    v.replace_items(&[]);
    assert_eq!(v.todos.len(), 1);
    v.clear_todos();
    v.draw().unwrap();
    assert!(!buffer_has(&v, "read registry"));
}
```

In `session_ui/mod.rs` tests, next to the existing replace test:

```rust
#[test]
fn apply_replaced_session_clears_todos_and_rewind_replace_keeps_them() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::TodosUpdated {
        items: vec![tools::TodoItem {
            id: "a".into(),
            content: "read".into(),
            status: tools::TodoStatus::Pending,
        }],
        prompt_text: "- [pending] a: read\n".into(),
    });
    v.replace_items(&[]);
    assert_eq!(v.todos.len(), 1);
    apply_replaced_session_to_view(
        &mut v,
        &PromptQueueView::default(),
        &[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "todo_write".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", "UNIQUE_TODO_RESULT"),
        ],
    );
    assert!(v.todos.is_empty(), "history must not refill the pane");
}
```

`permission.rs` `LayoutRequest` must gain `todo_list_rows: 0` or the crate will not compile. Do that in the same step as the struct change.

- [ ] **Step 6: Run the layout test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib allocate_screen_places_todo_list_between_status_and_queue`

Expected: FAIL to compile because `todo_list_rows` is missing.

- [ ] **Step 7: Add the band and the pane**

`stack_screen` takes `[u16; 11]`. Part order is header, transcript, card, confirmation, cue, toast, status, todo list, queue list, input, footer. `ScreenLayout.todo_list` is `rects[7]`. Shift queue, input, and footer one index to the right. `heights_sum` adds `todo_list.height` after `status.height`.

`allocate_stacked_screen` keeps a `todo_list` local from `req.todo_list_rows`. Add that argument after `status` in the `chrome` and `refresh` closures and in every call. After the card shrink loop and before the `queue_list` shrink loop:

```rust
while !fits_with_trans && todo_list > 0 {
    todo_list -= 1;
    fits_with_trans = refresh(
        header,
        card,
        confirmation,
        cue,
        toast,
        status,
        todo_list,
        queue_list,
        input,
        footer,
    );
}
```

The final `stack_screen` array and `restack_overlay_fallback_as_tiny` include `todo_list` at index 7. The permission-tiny array is `[0, 0, card_h, confirmation, 0, 0, 0, 0, 0, 0, 0]`. The slash-tiny array is `[0, 0, card_h, confirmation, 0, 0, 0, 0, 0, input, 0]`. Zero-height early return uses `[0; 11]`.

`TuiView` stores `todos: Vec<tools::TodoItem>` and `todo_list_area: Rect`. `apply_event` on `TodosUpdated` replaces `todos`. `draw_at` passes `todo_list_rows(self.todos.as_slice())` and, when `screen.todo_list.height > 0`, renders `Paragraph::new(render_todo_list(&self.todos, screen.todo_list.width as usize))` into that rect before the queue paragraph. Store `self.todo_list_area = screen.todo_list`.

On left mouse-down, if `self.todo_list_area.contains(pos)` and the area height is non-zero, return `None` before `begin_text_selection` and before `handle_click`. Do not change focus.

`SessionView::clear_todos` defaults to doing nothing. `TuiView::clear_todos` clears `self.todos` and sets `dirty`. `apply_replaced_session_to_view` calls `view.clear_todos()` before `replace_items`. `replace_items` does not touch `todos`.

- [ ] **Step 8: Run the view tests**

Run these one at a time. Expected: PASS.

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib todo_rows_
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib allocate_screen_places_todo_list_between_status_and_queue
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib allocate_screen_shrinks_todo_list_before_queue
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib allocate_screen_places_queue_list_between_status_and_input
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib todo_list_paints_above_the_composer_and_ignores_clicks
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib apply_replaced_session_clears_todos_and_rewind_replace_keeps_them
```

- [ ] **Step 9: Commit**

```bash
git add crates/nanobuild/src/tui/todo_list.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/card.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/overlays/permission.rs crates/nanobuild/src/ui/session_view.rs crates/nanobuild/src/session_ui/session_ops.rs crates/nanobuild/src/session_ui/mod.rs
git commit -m "feat: show the todo list above the composer"
```
