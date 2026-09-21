# Ctrl+C keep queued follow-ups Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ctrl+C stops the running turn and leaves the wait queue in the inline list; do not drip-feed the head. Manual `/compact` Ctrl+C still drops the queue. Idle Ctrl+C with only wait items clears the composer (or aborts in-place edit without drain).

**Architecture:** TUI Ctrl+C on a normal turn sends `Cancel { drop_queue: false }`. `complete_running_turn` skips `maybe_start_next` for every `Cancel`. `QueueAbortEdit` gains `drain`. Session UI uses a Ctrl+C-only work check (`running_prompt_id` / compact / ask / extension) and does not change `PromptQueueView::busy` or `cancellable_busy`. The list stays VisibleUnfocused (`unfocus_queue`, no `hide_queue`).

**Tech Stack:** Rust `shell` session actor + `nanobuild` TUI / session_ui. Tests in `crates/shell/tests/turn_loop.rs`, `crates/nanobuild` `--lib`, `session_ui_tests.rs`.

**Spec:** [2026-09-21-tui-ctrl-c-keep-queue-design.md](../specs/2026-09-21-tui-ctrl-c-keep-queue-design.md). Read it before coding.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-21-tui-ctrl-c-keep-queue-design.md`
- Normal-turn Ctrl+C: `drop_queue: false`; keep wait rows; clear inject on the cancelled target; do not `maybe_start_next`.
- Manual `/compact` (`compact_rx.is_some()`): `drop_queue: true`; `fail_queue`; leave `run_manual_compact`'s trailing `maybe_start_next` as-is (queue is empty).
- Auto-compact inside a running turn follows the normal-turn path (keep queue).
- Do not change `PromptQueueView::busy` or `cancellable_busy`.
- `/new`, `/exit`, `wait_cancel_ack`, `request_cancel`, headless `-p`: still `drop_queue: true`.
- Send now stays `QueueSendNow` and still `start_next_queued`.
- Finish / TerminalError still `maybe_start_next` (blocked by `queue_edit_hold`).
- No composer dump, no new “clear queue” key, no status-bar copy change.
- One cargo invocation, at most one TESTNAME unless a shared prefix is specified. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. Never `cargo test --workspace`. Never `cargo test --bin nanobuild`.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer.

## File map

| File | Responsibility |
| --- | --- |
| `crates/shell/src/session/actor.rs` | `handle_cancel` clear hold; `complete_running_turn` skip drip-feed on Cancel; `queue_abort_edit(drain)` |
| `crates/shell/src/session/commands.rs` | `QueueAbortEdit { drain: bool }` |
| `crates/shell/src/session/handle.rs` | `queue_abort_edit(drain: bool)` |
| `crates/shell/tests/turn_loop.rs` | actor keep-queue / abort-drain tests |
| `crates/nanobuild/src/ui/input_event.rs` | `CtrlC { queue_edit_aborted }`, `QueueAbortEdit { drain }` |
| `crates/nanobuild/src/tui/app.rs` | no `hide_queue` on Ctrl+C; emit abort flag; Esc `drain: true` |
| `crates/nanobuild/src/session_ui/input.rs` | Ctrl+C work check, compact vs turn `drop_queue`, idle abort |
| `crates/nanobuild/src/session_ui/session_ops.rs` | `handle_ctrl_c(..., drop_queue)` |
| `crates/nanobuild/src/session_ui_tests.rs` | exhaustive matches + Ctrl+C routing tests |

Task order: 1 → 2 → 3 → 4. Do not start a later task until the previous is committed.

---

### Task 1: Actor keeps the wait queue on `Cancel { drop_queue: false }`

**Files:**
- Modify: `crates/shell/src/session/actor.rs` (`handle_cancel` ~695, `complete_running_turn` ~762)
- Test: `crates/shell/tests/turn_loop.rs` (next to `cancel_drop_queue_true_cancels_running_and_queued` ~2537)

**Interfaces:**
- Consumes: `fail_queue`, `clear_target`, `maybe_start_next`, `start_next_queued`, `queue_edit_hold`, `wait_queue_state`, `gated_until_cancel`, `send_prompt`
- Produces: `handle_cancel(false)` leaves `queued`; `complete_running_turn` does not call `maybe_start_next` when `pending` is `Cancel { .. }`

- [ ] **Step 1: Write the failing tests** in `turn_loop.rs`. Reuse `gated_until_cancel`, `wait_queue_state`, `send_prompt`, `wait_running_key`.

```rust
#[tokio::test]
async fn cancel_drop_queue_false_keeps_queued_without_starting() {
    let started_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_c.clone()),
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();

    let c_rx = send_prompt(&h, "C", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    let b_rx = send_prompt(&h, "B", "second-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        respond_to: cancel_tx,
    });
    assert_eq!(
        timeout(Duration::from_secs(5), c_rx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .unwrap()
        .unwrap();
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    assert!(running.is_none());
    assert_eq!(queued[0].prompt_id, "A");
    assert_eq!(queued[1].prompt_id, "B");
    assert!(matches!(
        a_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        b_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(
        timeout(Duration::from_millis(200), started_a.notified())
            .await
            .is_err(),
        "Cancel(false) must not drip-feed A"
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn finish_after_kept_queue_starts_head() {
    let started_c = Arc::new(Notify::new());
    let started_d = Arc::new(Notify::new());
    let release_d = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_c.clone()),
        ScriptedResponse::Gated {
            started: started_d.clone(),
            release: release_d.clone(),
            events: vec![completed_event("from-d")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let _c_rx = send_prompt(&h, "C", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .unwrap();
    let _a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    let _b_rx = send_prompt(&h, "B", "second-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;

    let _d_rx = send_prompt(&h, "D", "new-turn", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_d.notified())
        .await
        .expect("idle D should start immediately");
    release_d.notify_one();
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("Completed D must drip-feed A");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn ctrl_c_clears_inject_keeps_row() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let _a_rx = send_prompt(&h, "A", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let a_key = wait_running_key(&mut ev, "A").await;
    let b_rx = send_prompt(
        &h,
        "B",
        "steer-me",
        FollowUpRoute::SteerCurrent {
            expected_target: a_key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| queued.len() == 1 && queued[0].inject).await;
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
    let (_, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.is_none()
            && queued.len() == 1
            && queued[0].prompt_id == "B"
            && !queued[0].inject
            && !queued[0].leased
    })
    .await;
    assert_eq!(queued[0].text, "steer-me");
    assert!(matches!(
        b_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn ctrl_c_clears_edit_hold_keeps_row() {
    let started_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_c.clone()),
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let _c_rx = send_prompt(&h, "C", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .unwrap();
    let _a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: false,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1 && queued[0].prompt_id == "A"
    })
    .await;
    assert!(
        timeout(Duration::from_millis(200), started_a.notified())
            .await
            .is_err(),
        "clearing hold on Cancel(false) must not drip-feed"
    );
    h.send(SessionCommand::Shutdown);
}
```

Keep `cancel_drop_queue_true_cancels_running_and_queued` unchanged. Do not retarget `queue_send_now_*` tests.

- [ ] **Step 2: Run one new test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop cancel_drop_queue_false_keeps_queued_without_starting
```

Expected: FAIL because A starts (`started_a` notifies) or A/B oneshots become `Cancelled`.

- [ ] **Step 3: Implement actor cancel keep-queue**

In `handle_cancel`, clear hold on `drop_queue: false` **before** the `running.is_none()` early return. Do not drain. `drop_queue: true` still uses `fail_queue` (which already clears hold).

```rust
fn handle_cancel(&mut self, drop_queue: bool, respond_to: oneshot::Sender<()>) {
    if !drop_queue {
        self.queue_edit_hold = None;
    }
    if self.running.is_none() {
        if drop_queue {
            self.fail_queue(TurnOutcome::Cancelled);
            self.publish_queue_state();
        } else {
            self.publish_queue_state();
        }
        self.cancel_running(respond_to);
        return;
    }
    // existing close_admission / merge_pending / fail_queue-or-clear_target / cancel_running
}
```

In `complete_running_turn`, after the Shutdown/Delete early return, replace the drip-feed tail:

```rust
self.flush_pending_skills_reload();
match pending {
    PendingTurnTransition::QueueSendNow { .. } => self.start_next_queued(),
    PendingTurnTransition::Cancel { .. } => {}
    PendingTurnTransition::Finish | PendingTurnTransition::TerminalError => {
        self.maybe_start_next();
    }
    PendingTurnTransition::Shutdown | PendingTurnTransition::Delete => {}
}
self.publish_queue_state();
```

Do **not** change `run_manual_compact`'s `Cancel` arm or its trailing `maybe_start_next`.

- [ ] **Step 4: Run the new tests plus the two regressions** (one cargo invocation; shared prefix)

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop cancel_drop_queue_
```

Then, separately only if the prefix is too broad, run:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop finish_after_kept_queue_starts_head
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop ctrl_c_clears_inject_keeps_row
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop ctrl_c_clears_edit_hold_keeps_row
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop queue_send_now_other_row_while_held_starts_that_row
```

Prefer one invocation with a tight prefix when it only hits this task's tests. Expected: pass.

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/session/actor.rs crates/shell/tests/turn_loop.rs
git commit -m "fix(shell): keep wait queue on Cancel without drip-feed"
```

---

### Task 2: `QueueAbortEdit { drain }`

**Files:**
- Modify: `crates/shell/src/session/commands.rs` (`QueueAbortEdit` ~132)
- Modify: `crates/shell/src/session/handle.rs` (`queue_abort_edit` ~136)
- Modify: `crates/shell/src/session/actor.rs` (`queue_abort_edit` ~626; mailbox arms ~1291 and ~1530)
- Modify: `crates/shell/tests/turn_loop.rs` (existing abort send + new drain tests)
- Modify: `crates/nanobuild/src/ui/input_event.rs`
- Modify: `crates/nanobuild/src/session_ui/input.rs` (`InputEvent::QueueAbortEdit` arm)
- Modify: `crates/nanobuild/src/tui/app.rs` (Esc emit + `edit_esc_aborts_*` match)
- Modify: `crates/nanobuild/src/session_ui_tests.rs` (every `SessionCommand::QueueAbortEdit` unit pattern → `QueueAbortEdit { .. }`)

**Interfaces:**
- Consumes: Task 1 `maybe_start_next` / `queue_edit_hold`
- Produces:

```rust
// commands.rs
QueueAbortEdit { drain: bool },

// handle.rs
pub fn queue_abort_edit(&self, drain: bool) {
    self.send(SessionCommand::QueueAbortEdit { drain });
}

// actor.rs
fn queue_abort_edit(&mut self, drain: bool) {
    self.queue_edit_hold = None;
    if drain {
        self.maybe_start_next();
    }
    self.publish_queue_state();
}

// input_event.rs
QueueAbortEdit { drain: bool },
```

- [ ] **Step 1: Write the failing actor test** (after `queue_edit_hold_blocks_drip_feed_until_abort`)

```rust
#[tokio::test]
async fn abort_edit_drain_false_clears_hold_without_starting() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let _c_rx = send_prompt(&h, "C", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .unwrap();
    let _a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1 && queued[0].prompt_id == "A"
    })
    .await;
    h.send(SessionCommand::QueueAbortEdit { drain: false });
    assert!(
        timeout(Duration::from_millis(200), started_a.notified())
            .await
            .is_err()
    );
    h.send(SessionCommand::QueueAbortEdit { drain: true });
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("Abort(true) still starts the head");
    h.send(SessionCommand::Shutdown);
}
```

Update `queue_edit_hold_blocks_drip_feed_until_abort` to send `QueueAbortEdit { drain: true }`.

- [ ] **Step 2: Run the new test and confirm it fails to compile** (unit variant has no fields)

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop abort_edit_drain_false_clears_hold_without_starting
```

Expected: compile error on `QueueAbortEdit { drain: false }`.

- [ ] **Step 3: Implement `drain` and update callers**

Mailbox (both `run_manual_compact` and main `run`):

```rust
Some(SessionCommand::QueueAbortEdit { drain }) => {
    self.queue_abort_edit(drain);
}
```

`input.rs`:

```rust
InputEvent::QueueAbortEdit { drain } => {
    self.handle.queue_abort_edit(drain);
    None
}
```

Esc in `app.rs` `try_handle_esc_policy`:

```rust
return EscPolicy::Handled(Some(InputEvent::QueueAbortEdit { drain: true }));
```

`edit_esc_aborts_and_restores_stash_without_rewind` matches `Some(InputEvent::QueueAbortEdit { drain: true })`.

Replace every `SessionCommand::QueueAbortEdit` in `session_ui_tests.rs` with `SessionCommand::QueueAbortEdit { .. }`.

- [ ] **Step 4: Run tests**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop abort_edit_drain_false_clears_hold_without_starting
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop queue_edit_hold_blocks_drip_feed_until_abort
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- edit_esc_aborts_and_restores_stash_without_rewind
```

Expected: pass. `cargo check -p nanobuild --offline --lib` must compile (`session_ui_tests` is `--tests`; also)

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test session_ui_tests -- --list
```

Expected: lists tests (proves exhaustive matches compile).

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/session/commands.rs crates/shell/src/session/handle.rs crates/shell/src/session/actor.rs crates/shell/tests/turn_loop.rs crates/nanobuild/src/ui/input_event.rs crates/nanobuild/src/session_ui/input.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/session_ui_tests.rs
git commit -m "feat: add drain flag to QueueAbortEdit"
```

---

### Task 3: TUI keeps the list and reports edit abort

**Files:**
- Modify: `crates/nanobuild/src/ui/input_event.rs` (`CtrlC`)
- Modify: `crates/nanobuild/src/tui/app.rs` (Ctrl+C key arm ~389; tests that match `InputEvent::CtrlC`)
- Modify: `crates/nanobuild/src/session_ui/input.rs` and `session_ui_tests.rs` only as needed to compile (`CtrlC { queue_edit_aborted: false }` / `{ .. }`). Do not implement the new Ctrl+C policy yet.

**Interfaces:**
- Consumes: `restore_queue_edit_stash`, `unfocus_queue`
- Produces:

```rust
InputEvent::CtrlC { queue_edit_aborted: bool }
```

- [ ] **Step 1: Write the failing TUI tests** (replace `ctrl_c_hide_does_not_auto_show_on_next_draw` ~9961)

```rust
#[test]
fn ctrl_c_keeps_unfocused_queue_list() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(v.overlays.queue_focused());
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC { queue_edit_aborted: false })
    ));
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "Ctrl+C unfocuses and keeps the list"
    );
    assert!(!v.queued.is_empty());
    let _ = v.draw();
    assert!(
        buffer_has(&v, "Queued follow-up inputs"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn ctrl_c_aborts_queue_edit_and_restores_stash() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.set_input("old draft");
    let _ = v.handle_crossterm(key('e'));
    v.set_input("half-edited");
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC { queue_edit_aborted: true })
    ));
    assert_eq!(v.input.buffer(), "old draft");
    assert!(v.editing_queue.is_none());
    assert!(v.overlays.queue.is_some());
}
```

Update every `Some(InputEvent::CtrlC)` match in `app.rs` to `Some(InputEvent::CtrlC { .. })`. Update `input_tx.send(InputEvent::CtrlC)` in `session_ui_tests.rs` to `InputEvent::CtrlC { queue_edit_aborted: false }` so the crate compiles after the enum change.

- [ ] **Step 2: Run the new list test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- ctrl_c_keeps_unfocused_queue_list
```

Expected: FAIL `queue is None` (today `hide_queue()`).

- [ ] **Step 3: Implement TUI Ctrl+C**

Replace the Ctrl+C arm (~389):

```rust
Event::Key(key) if ctrl_char(&key, 'c') => {
    let queue_edit_aborted = self.editing_queue.is_some();
    self.restore_queue_edit_stash();
    self.editing_queue = None;
    self.cancel_esc_arm();
    self.close_modal();
    self.overlays.copy = None;
    self.overlays.status = None;
    self.overlays.model = None;
    self.overlays.rename = None;
    self.overlays.unfocus_queue();
    Some(InputEvent::CtrlC { queue_edit_aborted })
}
```

Do **not** call `hide_queue()` here. Leave `close_all` / `OverlayKind::Queue` close as today.

- [ ] **Step 4: Run TUI tests**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- ctrl_c_
```

Expected: `ctrl_c_keeps_unfocused_queue_list`, `ctrl_c_aborts_queue_edit_and_restores_stash`, `ctrl_c_always_becomes_ctrl_c`, `ctrl_c_cancels_clear_arm_so_next_esc_rearms` pass.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/ui/input_event.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/session_ui/input.rs crates/nanobuild/src/session_ui_tests.rs
git commit -m "fix(tui): keep queue list visible on Ctrl+C"
```

If `input.rs` still matches `InputEvent::CtrlC` without fields, add `{ queue_edit_aborted }` in the match and ignore the flag until Task 4 (must compile).

---

### Task 4: Session UI Ctrl+C routing

**Files:**
- Modify: `crates/nanobuild/src/session_ui/session_ops.rs` (`handle_ctrl_c`)
- Modify: `crates/nanobuild/src/session_ui/input.rs` (`InputEvent::CtrlC` arm ~313)
- Modify: `crates/nanobuild/src/session_ui_tests.rs` (`CompactLatch` records `drop_queue`; new routing tests)

**Interfaces:**
- Consumes: Task 2 `queue_abort_edit(drain)`, Task 3 `CtrlC { queue_edit_aborted }`
- Produces:

```rust
pub(crate) fn ctrl_c_work_outstanding(
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    has_ask: bool,
    extension_busy: bool,
) -> bool {
    queue.running_prompt_id.is_some()
        || compact_rx.is_some()
        || has_ask
        || extension_busy
}

pub(crate) fn handle_ctrl_c(
    handle: &SessionHandle,
    active_ask: &mut Option<PermissionAsk>,
    cancel_ack: &mut Option<oneshot::Receiver<()>>,
    work_outstanding: bool,
    drop_queue: bool,
) -> Option<i32>
```

`handle_ctrl_c` still returns `Some(1)` when `cancel_ack` is already `Some`. When `work_outstanding`, send `Cancel { drop_queue }` as given. Do not hard-code `false`.

Do **not** change `cancellable_busy` or `PromptQueueView::busy`.

- [ ] **Step 1: Write the failing session_ui tests**

Extend `CompactLatch` with `last_drop_queue: Arc<Mutex<Option<bool>>>`. In the fake handle `Cancel` arm, store `drop_queue` before counting. Update `ctrl_c_during_compact_sends_cancel_without_exiting` to assert `last_drop_queue == Some(true)`.

Add a recording handle (same pattern as `spawn_idle_handle_at`) that pushes every `SessionCommand` into `Arc<Mutex<Vec<String>>>` labels: `cancel:{true|false}`, `abort:{true|false}`. Drive `SessionRuntime::dispatch_input` if a test helper already exists; otherwise send `InputEvent` through the same `start_*_ui` harness used by compact tests, with `queue.running_prompt_id` / `queued` preloaded on the runtime's `PromptQueueView` via `apply(PromptQueueState { ... })` before the event.

Minimum new tests (names from the spec):

1. `idle_ctrl_c_clears_draft_keeps_queue` — `running_prompt_id: None`, two queued rows, composer `"D"`. `CtrlC { queue_edit_aborted: false }`. No `Cancel` sent, no `cancel_ack`, input empty, `queue.queued_count() == 2`, `queue.busy() == true`.
2. `idle_edit_ctrl_c_sends_abort_without_drain` — same idle queue, `CtrlC { queue_edit_aborted: true }`. Exactly one `QueueAbortEdit { drain: false }`. Do not `clear_input` (composer still `"D"` if the test view still holds it; if using NullView, at least assert no Cancel and no `clear` side effect you can observe).
3. `running_edit_ctrl_c_uses_single_cancel` — `running_prompt_id: Some("C")`, `CtrlC { queue_edit_aborted: true }`. One `Cancel { drop_queue: false }`, zero `QueueAbortEdit`.
4. `second_ctrl_c_before_ack_exits` — after a Cancel is in flight (`cancel_ack` Some), even if `running_prompt_id` is already `None`, second `CtrlC` returns `Some(1)`.
5. `ctrl_c_during_compact_sends_drop_queue_true` — assertion on the existing compact test.
6. Intercept: open rewind (`rewind_rx` Some) with `queue_edit_aborted: true` — no idle `clear_input`; send `QueueAbortEdit { drain: false }` because the intercept returns without `fail_queue`. Delete-in-progress intercept that will `fail_queue` later may skip Abort.

Reuse `ctrl_c_during_compact_sends_cancel_without_exiting` rather than duplicating the compact harness.

- [ ] **Step 2: Run `idle_ctrl_c_clears_draft_keeps_queue` and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test session_ui_tests idle_ctrl_c_clears_draft_keeps_queue
```

Expected: FAIL because today's `cancellable_busy` is true whenever queued is non-empty, so Ctrl+C sends `Cancel { drop_queue: true }` and/or sets cancelling.

- [ ] **Step 3: Implement routing**

Add `ctrl_c_work_outstanding` in `session_ops.rs`. Change `handle_ctrl_c` to take `drop_queue: bool` and `work_outstanding: bool` (the latter replaces today's `turn_running` for the send condition, together with `had_ask`).

Rewrite the `InputEvent::CtrlC` arm after the existing rewind/delete/replace intercepts:

```rust
InputEvent::CtrlC { queue_edit_aborted } => {
    // existing intercepts first; if they return, and queue_edit_aborted,
    // send QueueAbortEdit { drain: false } unless that intercept is a
    // drop-queue session op (Delete / replace already cancelling).
    if self.cancel_ack.is_some() {
        return Some(1);
    }
    let had_ask = self.active_ask.is_some();
    let connecting = self.handle.extension_snapshot().in_flight.is_some();
    let extension_busy =
        connecting || self.mcp_rx.is_some() || self.skills_rx.is_some();
    let compacting = self.compact_rx.is_some();
    let work = ctrl_c_work_outstanding(
        &self.queue,
        &self.compact_rx,
        had_ask,
        extension_busy,
    );
    if work {
        let drop_queue = compacting;
        if let Some(code) = handle_ctrl_c(
            &self.handle,
            &mut self.active_ask,
            &mut self.cancel_ack,
            true,
            drop_queue,
        ) {
            return Some(code);
        }
        if had_ask {
            view.set_permission_ask(None);
        }
        if had_ask
            || self.queue.running_prompt_id.is_some()
            || compacting
            || extension_busy
        {
            view.set_cancelling();
        }
        return None;
    }
    if queue_edit_aborted {
        self.handle.queue_abort_edit(false);
        return None;
    }
    if !view.input_is_empty() {
        view.clear_input();
    }
    None
}
```

Intercepts that `return None` before this block must, when `queue_edit_aborted`, call `queue_abort_edit(false)` unless they already triggered `fail_queue` / `request_cancel`.

Never `view.clear_input()` when `queue_edit_aborted` is true (the TUI already restored stash).

- [ ] **Step 4: Run session_ui Ctrl+C tests**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test session_ui_tests ctrl_c_
```

Also:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test session_ui_tests idle_ctrl_c_clears_draft_keeps_queue
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test session_ui_tests idle_edit_ctrl_c_sends_abort_without_drain
```

Expected: pass. `ctrl_c_during_compact_*` still does not exit on the first Ctrl+C.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/session_ui/session_ops.rs crates/nanobuild/src/session_ui/input.rs crates/nanobuild/src/session_ui_tests.rs
git commit -m "fix(tui): keep wait queue on Ctrl+C except manual compact"
```

---

## Self-review

| Spec item | Task |
| --- | --- |
| `Cancel(false)` keeps rows, no drip-feed | 1 |
| Later Completed drip-feeds head | 1 `finish_after_kept_queue_starts_head` |
| `Cancel(true)` still drops (`/exit`) | 1 existing test |
| Send now still starts selected | 1 regression |
| Clear inject, keep row | 1 |
| `handle_cancel(false)` clears hold, no drain | 1 |
| `QueueAbortEdit { drain }` Esc true / Ctrl+C idle false | 2 |
| TUI no `hide_queue`; Unfocused; `queue_edit_aborted` | 3 |
| Compact `drop_queue: true` | 4 |
| Idle wait-queue Ctrl+C clears draft only | 4 |
| Idle edit Ctrl+C abort false, second press clears stash | 3+4 |
| Running edit: single Cancel, no Abort | 4 |
| Second Ctrl+C before ack exits | 4 |
| Intercept still releases hold | 4 |
| Do not change `busy()` / `cancellable_busy` | 4 |
| Headless `-p` stays `drop_queue: true` | no code (already) |
| Manual compact loop `maybe_start_next` untouched | 1 non-goal |

No placeholders. `InputEvent::CtrlC` and `QueueAbortEdit` field names are consistent across tasks.
