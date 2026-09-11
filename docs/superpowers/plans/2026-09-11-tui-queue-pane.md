# TUI Queue Pane Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Users inspect, edit, delete, and reorder queued prompts, and Send now cancels the running turn without dropping the rest of the queue. Ctrl+C still cancels the turn **and** the whole queue.

**Architecture:** Expand `PromptQueueState` to carry queued items. Add `QueueRemove` / `QueueReorder` / `QueueTake` / `QueueSendNow`. `SessionCommand::Cancel { drop_queue: bool, ... }`. TUI `set_queue_pane` is distinct from `set_queue`.

**Tech Stack:** session actor `VecDeque<QueuedPrompt>`, existing footer `queued N`, 8-row cards.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-11-tui-queue-pane-design.md`
- Slash slot: after `/rename` if present, else after `/model`, before `/exit`.
- Pane shows preview lines only; full text via `e`.
- `↑` opens the pane only when input is empty, `queued.len() > 0`, focus Input, no higher overlay.
- Do not edit the running prompt.
- Skill queued items: reorder/delete/send-now keep Skill; `e` takes `original_input` as a normal prompt later.

---

### Task 1: Queue view + event payload

**Files:**
- Modify: `crates/nanobuild-shell/src/session/events.rs` `PromptQueueState`
- Modify: `crates/nanobuild/src/session_ui.rs` `PromptQueueView`
- Modify: `crates/nanobuild-shell/src/session/actor.rs` `publish_queue_state`
- Modify: every `PromptQueueState { queued_count` match in tests (`turn_loop.rs`, `session_ui.rs`, `transcript.rs`, `skills_cli.rs`, `session_ui_tests.rs`)

**Interfaces:**
- Produces:

```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueuedKind { Prompt, Skill }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPromptView {
    pub prompt_id: String,
    pub preview: String,
    pub text: String,
    pub kind: QueuedKind,
}

// SessionEvent::PromptQueueState {
//     running_prompt_id: Option<String>,
//     queued: Vec<QueuedPromptView>, // head sent first
// }
```

`PromptQueueView { running_prompt_id, queued: Vec<...> }` with `queued_count()` / `busy()` helpers. Footer still uses `queued.len()`.

`TuiApp::set_queue` today only stores `queued_count: usize`. Change it to keep `Vec<QueuedPromptView>` (or the whole `PromptQueueView`). `QueuePane { selected }` reads that vec — do not keep a second copy of prompt text in the pane.

- [ ] **Step 1: Failing compile** after changing the struct — update tests to `queued: vec![]` / `queued: vec![...]`. Add a unit test that `publish_queue_state` after enqueue includes `text` and FIFO order.

- [ ] **Step 2: Workspace compile FAIL then fix matches**

- [ ] **Step 3: Implement mapping from `QueuedPrompt.request`:** Prompt text / Skill `original_input`; preview via existing `first_line_truncated(..., 80)`.

- [ ] **Step 4: `cargo test --workspace --lib` PASS**

- [ ] **Step 5: Commit** `feat(session): publish full queued prompt views`

---

### Task 2: Queue commands + `Cancel.drop_queue`

**Files:**
- Modify: `crates/nanobuild-shell/src/session/commands.rs`
- Modify: `crates/nanobuild-shell/src/session/actor.rs`
- Modify: `crates/nanobuild-shell/src/session/handle.rs`
- Modify: Ctrl+C path in `session_ui.rs` to pass `drop_queue: true`
- Test: `crates/nanobuild-shell/tests/turn_loop.rs`

**Interfaces:**

```rust
SessionCommand::Cancel { drop_queue: bool, respond_to: oneshot::Sender<()> },
SessionCommand::QueueRemove { prompt_id: String },
SessionCommand::QueueReorder { prompt_id: String, delta: i32 },
SessionCommand::QueueTake { prompt_id: String, respond_to: oneshot::Sender<Option<String>> },
SessionCommand::QueueSendNow { prompt_id: String },
```

- Remove: cancel that item's oneshot with `TurnOutcome::Cancelled`; running unchanged
- Reorder: swap ±1, clamp; running not in the list
- Take: remove + return `text` (skill → original_input)
- Send now: move item to front; if no running `start_next_queued`; if running `cancel_running` **without** fail_queue
- Cancel `{ drop_queue: true }`: today's `fail_queue` + `cancel_running`

- [ ] **Step 1: Failing tests**
  - enqueue A,B while C running; SendNow B → C cancelled, next started is B, A still queued
  - Ctrl+C equivalent `drop_queue: true` cancels running and A,B
  - Take returns text and count-1

Use the existing scripted sampler / turn_loop harness.

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement.** Find every `SessionCommand::Cancel { respond_to }` and add `drop_queue: true` except Send now.

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(session): edit, reorder, and send-now queued prompts`

---

### Task 3: `/queue` overlay + empty-input ↑

**Files:**
- Modify: `crates/nanobuild/src/input.rs`, `tui/slash.rs` (`SlashCommand::Queue`)
- Modify: `crates/nanobuild/src/tui/mod.rs` `set_queue_pane(Option<QueuePane>) -> bool`
- Modify: `crates/nanobuild/src/tui/app.rs` — pane in the copy/status/model/rename group; keys per spec; footer hint; close when `queued` becomes empty. Also `slash_rows.max(queue_rows)`, `modal_overlay_open`, click/paste swallow, `input_focused`, `begin_text_selection`.
- Modify: `crates/nanobuild/src/session_ui.rs` — `/queue` empty → toast `queue empty`; NullView prints `1. preview` FIFO
- Test: `app.rs`, `session_ui_tests.rs`

**Interfaces:**
- `QueuePane { selected: usize }`
- Empty input `↑`: if `self.queued > 0 && input empty && focus Input && !modal` open pane; else existing history

- [ ] **Step 1: Failing tests** for `/queue` usage, empty toast, ↑ with 2 queued opens pane, ↑ with 0 does not, `j`/`k` emit reorder (or apply locally then command), `d` remove, `e` take into input with `replaced draft` toast when draft nonempty

TUI may apply reorder optimistically only after actor echo via `set_queue`. Prefer: key → `InputEvent::QueueReorder { prompt_id, delta }` handled in session_ui.

```rust
InputEvent::QueueRemove(String),
InputEvent::QueueReorder { prompt_id: String, delta: i32 },
InputEvent::QueueTake(String),
InputEvent::QueueSendNow(String),
```

- [ ] **Step 2: FAIL**

- [ ] **Step 3: Implement.** `j` moves selection with the swapped row.

- [ ] **Step 4: PASS**

- [ ] **Step 5: Commit** `feat(tui): add /queue pane`

---

### Task 4: README

**Files:** `README.md`, `README.zh-CN.md`

- [ ] Enter during a turn still queues. `/queue` or empty ↑ reviews. `e`/`d`/`j`/`k`/Enter. Ctrl+C drops the queue; Send now only cancels the current turn.

- [ ] Commit `docs: document the queue pane`
