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
- One cargo invocation per step, at most one TESTNAME unless a shared prefix is specified. Task 1 prefix `keep_queued_`. Task 2 prefix `abort_edit_drain_`. Task 3 prefix `ctrl_c_keeps_queue_`. Task 4 prefix `ctrl_c_keep_queue_`. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. Never `cargo test --workspace`. Never `cargo test --bin nanobuild`.
- Session UI Ctrl+C tests use `test_runtime()` + `cmd_rx` (same pattern as `queue_edit_steer_keeps_drain_fallback_for_stale_target`). Do not invent a new loop harness.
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

- [ ] **Step 1: Write the failing tests** in `turn_loop.rs`. Reuse `gated_until_cancel`, `wait_queue_state`, `send_prompt`, `wait_running_key`, `spawn_session_with_chat`, `seed_user_turns`. Name every new test with prefix `keep_queued_`.

```rust
#[tokio::test]
async fn keep_queued_on_cancel_false_without_starting() {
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
async fn keep_queued_finish_after_cancel_starts_head() {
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
async fn keep_queued_clears_inject_keeps_row() {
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
async fn keep_queued_clears_edit_hold_while_running() {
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

#[tokio::test]
async fn keep_queued_idle_cancel_false_clears_hold_without_starting() {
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
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1 && queued[0].prompt_id == "A"
    })
    .await;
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
        "idle Cancel(false) must clear hold without drip-feed"
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn keep_queued_send_now_still_starts_selected() {
    let started_c = Arc::new(Notify::new());
    let started_b = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_c.clone()),
        ScriptedResponse::Gated {
            started: started_b.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-b")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let c_rx = send_prompt(&h, "C", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .unwrap();
    let _a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    let _b_rx = send_prompt(&h, "B", "selected", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueSendNow {
        prompt_id: "B".into(),
    });
    assert_eq!(
        timeout(Duration::from_secs(5), c_rx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), started_b.notified())
        .await
        .expect("Send now must start selected B");
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("B") && queued.len() == 1
    })
    .await;
    assert_eq!(running.as_deref(), Some("B"));
    assert_eq!(queued[0].prompt_id, "A");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn keep_queued_manual_compact_cancel_true_drops_rows() {
    let started = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, chat) = spawn_session_with_chat(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("compact-sum")],
        },
        ScriptedResponse::Gated {
            started: started_a.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-a")],
        },
    ])
    .await;
    seed_user_turns(&chat, 5).await;
    let mut ev = h.subscribe().unwrap();
    let (compact_tx, compact_rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: compact_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("compact sampling should start");
    let a_rx = send_prompt(&h, "A", "first-queued", FollowUpRoute::Queue);
    let b_rx = send_prompt(&h, "B", "second-queued", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), rx).await.unwrap().unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), a_rx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    assert_eq!(
        timeout(Duration::from_secs(2), b_rx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.is_empty()
    })
    .await;
    let compact_result = timeout(Duration::from_secs(2), compact_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(compact_result.is_err(), "compact must report cancelled");
    assert!(
        timeout(Duration::from_millis(200), started_a.notified())
            .await
            .is_err(),
        "empty queue after compact cancel must not start A"
    );
    h.send(SessionCommand::Shutdown);
}
```

Keep `cancel_drop_queue_true_cancels_running_and_queued` unchanged (covered for `/exit` by `keep_queued_manual_compact_cancel_true_drops_rows` plus that existing test). Auto-compact-in-turn is the same actor path as `keep_queued_on_cancel_false_without_starting`; do not add a separate compact-in-sample fixture.

- [ ] **Step 2: Run one new test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop keep_queued_on_cancel_false_without_starting
```

Expected: FAIL because A starts (`started_a` notifies). Today `Cancel { drop_queue: false }` already keeps oneshots; the hole is `complete_running_turn` calling `maybe_start_next`.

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

- [ ] **Step 4: Run the new tests** (one cargo invocation; shared prefix)

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop keep_queued_
```

Expected: all `keep_queued_*` tests pass.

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

#[tokio::test]
async fn abort_edit_drain_false_then_completed_turn_starts_head() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_d = Arc::new(Notify::new());
    let release_d = Arc::new(Notify::new());
    let started_a = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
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
    let _d_rx = send_prompt(&h, "D", "new-turn", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_d.notified())
        .await
        .expect("idle D starts");
    release_d.notify_one();
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("Completed D must drip-feed A after Abort(false)");
    h.send(SessionCommand::Shutdown);
}
```

Update `queue_edit_hold_blocks_drip_feed_until_abort` to send `QueueAbortEdit { drain: true }`.

- [ ] **Step 2: Run the new test and confirm it fails to compile** (unit variant has no fields)

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop abort_edit_drain_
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
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop abort_edit_drain_
```

Expected: `abort_edit_drain_false_clears_hold_without_starting` and `abort_edit_drain_false_then_completed_turn_starts_head` pass. Then one compile check:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test session_ui_tests -- --list
```

Expected: lists tests (exhaustive `QueueAbortEdit { .. }` matches compile). `queue_edit_hold_blocks_drip_feed_until_abort` is updated in this task; it is picked up by a later full `turn_loop` run. If the list command is the second invocation, skip the shell prefix rerun.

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

- [ ] **Step 1: Write the failing TUI tests.** Delete `ctrl_c_hide_does_not_auto_show_on_next_draw` (~9961).

```rust
#[test]
fn ctrl_c_keeps_queue_list_unfocused() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    assert!(v.overlays.queue_focused());
    assert_eq!(v.overlays.queue_prev_len, 2);
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC { queue_edit_aborted: false })
    ));
    assert!(
        v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
        "Ctrl+C unfocuses and keeps the list"
    );
    assert_eq!(v.overlays.queue_prev_len, 2, "must not reset auto-show edge");
    assert!(!v.queued.is_empty());
    let _ = v.draw();
    assert!(
        buffer_has(&v, "Queued follow-up inputs"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn ctrl_c_keeps_queue_list_after_edit_restores_stash() {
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

#[test]
fn ctrl_c_keeps_queue_list_after_edit_with_empty_stash() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    assert!(v.input.buffer().is_empty());
    let _ = v.handle_crossterm(key('e'));
    v.set_input("half-edited");
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(InputEvent::CtrlC { queue_edit_aborted: true })
    ));
    assert!(v.input.buffer().is_empty());
    assert!(v.editing_queue.is_none());
    assert!(v.overlays.queue.is_some());
}
```

Update every `Some(InputEvent::CtrlC)` match in `app.rs` to `Some(InputEvent::CtrlC { .. })`. Update `input_tx.send(InputEvent::CtrlC)` in `session_ui_tests.rs` to `InputEvent::CtrlC { queue_edit_aborted: false }` so the crate compiles after the enum change.

- [ ] **Step 2: Run the new list test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- ctrl_c_keeps_queue_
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
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- ctrl_c_keeps_queue_
```

Expected: the three new `ctrl_c_keeps_queue_*` tests pass. Existing `ctrl_c_always_becomes_ctrl_c` still compiles via `InputEvent::CtrlC { .. }`.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/ui/input_event.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/session_ui/input.rs crates/nanobuild/src/session_ui_tests.rs
git commit -m "fix(tui): keep queue list visible on Ctrl+C"
```

If `input.rs` still matches `InputEvent::CtrlC` without fields, add `{ queue_edit_aborted }` in the match and ignore the flag until Task 4 (must compile).

---

### Task 4: Session UI Ctrl+C routing

**Files:**
- Modify: `crates/nanobuild/src/session_ui/session_ops.rs` (`handle_ctrl_c`; add `ctrl_c_work_outstanding`)
- Modify: `crates/nanobuild/src/session_ui/input.rs` (`InputEvent::CtrlC` arm ~313)
- Modify: `crates/nanobuild/src/session_ui_tests.rs`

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

`handle_ctrl_c` returns `Some(1)` when `cancel_ack` is already `Some`. When `work_outstanding`, send `Cancel { drop_queue }` as given. Do not hard-code `false`.

Do **not** change `cancellable_busy` or `PromptQueueView::busy`.

- [ ] **Step 1: Fix the test view, then write failing tests**

`RecordingView::clear_input` today only calls `inner.clear_input()` and leaves `input_text`. Idle Ctrl+C tests cannot see a cleared draft until this is fixed:

```rust
fn set_cancelling(&mut self) {
    self.cancelling.fetch_add(1, Ordering::SeqCst);
    self.inner.set_cancelling();
}
fn clear_input(&mut self) {
    *self.input_text.lock().expect("input_text") = Some(String::new());
    self.inner.clear_input();
}
```

Add `cancelling: Arc<AtomicUsize>` to `RecordingView::new`.

Add helpers next to `test_runtime`:

```rust
fn runtime_with_mailbox() -> (SessionRuntime, mpsc::UnboundedReceiver<SessionCommand>) {
    let mut rt = test_runtime();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    rt.handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "dummy".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/dummy.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    (rt, cmd_rx)
}

fn wait_item(id: &str, text: &str) -> QueuedPromptView {
    QueuedPromptView {
        prompt_id: id.into(),
        preview: text.into(),
        text: text.into(),
        kind: QueuedKind::Prompt,
        inject: false,
        leased: false,
    }
}
```

```rust
#[tokio::test]
async fn ctrl_c_keep_queue_idle_clears_draft() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.queued = vec![wait_item("A", "a"), wait_item("B", "b")];
    assert!(rt.queue.busy());
    let mut view = RecordingView::new();
    let cancelling = view.cancelling.clone();
    view.set_input("D");
    let code = rt
        .dispatch_input(
            InputEvent::CtrlC {
                queue_edit_aborted: false,
            },
            &mut view,
        )
        .await;
    assert!(code.is_none());
    assert!(cmd_rx.try_recv().is_err(), "idle wait-queue must not Cancel");
    assert!(rt.cancel_ack.is_none());
    assert_eq!(view.input_text.lock().unwrap().as_deref(), Some(""));
    assert_eq!(rt.queue.queued_count(), 2);
    assert_eq!(cancelling.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ctrl_c_keep_queue_idle_edit_sends_abort_false() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.queued = vec![wait_item("A", "first-queued")];
    let mut view = RecordingView::new();
    view.set_input("D");
    let code = rt
        .dispatch_input(
            InputEvent::CtrlC {
                queue_edit_aborted: true,
            },
            &mut view,
        )
        .await;
    assert!(code.is_none());
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::QueueAbortEdit { drain: false })
    ));
    assert!(cmd_rx.try_recv().is_err());
    assert_eq!(view.input_text.lock().unwrap().as_deref(), Some("D"));
    assert!(rt.cancel_ack.is_none());
}

#[tokio::test]
async fn ctrl_c_keep_queue_running_edit_sends_only_cancel_false() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "first-queued")];
    let mut view = RecordingView::new();
    view.set_input("D");
    rt.dispatch_input(
        InputEvent::CtrlC {
            queue_edit_aborted: true,
        },
        &mut view,
    )
    .await;
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Cancel {
            drop_queue: false,
            ..
        })
    ));
    assert!(cmd_rx.try_recv().is_err(), "must not also Abort");
    assert_eq!(view.input_text.lock().unwrap().as_deref(), Some("D"));
}

#[tokio::test]
async fn ctrl_c_keep_queue_second_before_ack_exits() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.queued = vec![wait_item("A", "a")];
    rt.queue.running_prompt_id = None;
    let (tx, rx) = oneshot::channel();
    rt.cancel_ack = Some(rx);
    let _keep_ack = tx;
    let code = rt
        .dispatch_input(
            InputEvent::CtrlC {
                queue_edit_aborted: false,
            },
            &mut RecordingView::new(),
        )
        .await;
    assert_eq!(code, Some(1));
}

#[tokio::test]
async fn ctrl_c_keep_queue_rewind_intercept_aborts_edit() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    let (_tx, rx) = oneshot::channel::<RewindReport>();
    rt.rewind_rx = Some(rx);
    rt.queue.queued = vec![wait_item("A", "first-queued")];
    let mut view = RecordingView::new();
    view.set_input("D");
    let code = rt
        .dispatch_input(
            InputEvent::CtrlC {
                queue_edit_aborted: true,
            },
            &mut view,
        )
        .await;
    assert!(code.is_none());
    assert!(view
        .toasts
        .lock()
        .unwrap()
        .iter()
        .any(|t| t == "rewind cannot be stopped"));
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::QueueAbortEdit { drain: false })
    ));
    assert_eq!(view.input_text.lock().unwrap().as_deref(), Some("D"));
}

#[tokio::test]
async fn ctrl_c_keep_queue_compact_sends_true() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (mut ui, input_tx, latch) = start_compact_ui(open_rx).await;
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
        })
        .unwrap();
    assert_ui_still_running(&mut ui, "first ctrl-c during compact").await;
    assert_eq!(
        *latch.last_drop_queue.lock().unwrap(),
        Some(true),
        "manual compact Ctrl+C must drop_queue"
    );
    let _ = open_tx.send(());
    assert_ui_still_running(&mut ui, "after compact cancel ack").await;
    input_tx.send(InputEvent::Eof).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(code, 0);
}
```

Extend `CompactLatch` with `last_drop_queue: Arc<Mutex<Option<bool>>>`. In the fake handle `Cancel` arm, store `drop_queue` before counting.

- [ ] **Step 2: Run one new test and confirm it fails**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test session_ui_tests ctrl_c_keep_queue_idle_clears_draft
```

Expected: FAIL because today's `cancellable_busy` is true whenever queued is non-empty, so Ctrl+C sends `Cancel { drop_queue: true }`.

- [ ] **Step 3: Implement routing**

Put `ctrl_c_work_outstanding` in `session_ops.rs`. Change `handle_ctrl_c` to take `work_outstanding` and `drop_queue`.

In `dispatch_input`, bind `InputEvent::CtrlC { queue_edit_aborted }` **before** intercepts so intercepts can use the flag.

Intercepts that `return None` without `fail_queue` / `request_cancel` (rewind overlay toast, pending_rewind close, pending_delete overlay close, `after_cancel == Delete` reset, `replace_phase == Creating`) must, when `queue_edit_aborted`, send `QueueAbortEdit { drain: false }` before returning. `delete_rx.is_some()` and `request_cancel` paths skip Abort (`fail_queue` is coming).

After intercepts:

```rust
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
    if let Some(code) = handle_ctrl_c(
        &self.handle,
        &mut self.active_ask,
        &mut self.cancel_ack,
        true,
        compacting,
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
```

Never `view.clear_input()` when `queue_edit_aborted` is true.

- [ ] **Step 4: Run Task 4 tests** (one prefix)

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --test session_ui_tests ctrl_c_keep_queue_
```

Expected: all `ctrl_c_keep_queue_*` tests pass, including `ctrl_c_keep_queue_compact_sends_true`.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/session_ui/session_ops.rs crates/nanobuild/src/session_ui/input.rs crates/nanobuild/src/session_ui_tests.rs
git commit -m "fix(tui): keep wait queue on Ctrl+C except manual compact"
```

---

## Self-review

| Spec item | Task |
| --- | --- |
| `Cancel(false)` keeps rows, no drip-feed | 1 `keep_queued_on_cancel_false_without_starting` |
| Later Completed drip-feeds head | 1 `keep_queued_finish_after_cancel_starts_head` |
| `Cancel(true)` still drops (`/exit` / compact) | 1 existing `cancel_drop_queue_true_*` + `keep_queued_manual_compact_cancel_true_drops_rows` |
| Send now still starts selected | 1 `keep_queued_send_now_still_starts_selected` |
| Clear inject, keep row | 1 `keep_queued_clears_inject_keeps_row` |
| `handle_cancel(false)` clears hold, running or idle | 1 `keep_queued_clears_edit_hold_while_running` + `keep_queued_idle_cancel_false_clears_hold_without_starting` |
| `QueueAbortEdit { drain }` Esc true / Ctrl+C idle false | 2 |
| Abort(false) then later Completed starts head | 2 `abort_edit_drain_false_then_completed_turn_starts_head` |
| TUI no `hide_queue`; Unfocused; `queue_prev_len` | 3 |
| Empty stash restore | 3 `ctrl_c_keeps_queue_list_after_edit_with_empty_stash` |
| Compact session_ui `drop_queue: true` | 4 `ctrl_c_keep_queue_*` + compact latch |
| Idle wait-queue Ctrl+C clears draft only | 4 `ctrl_c_keep_queue_idle_clears_draft` |
| Idle edit Ctrl+C abort false, stash kept | 4 `ctrl_c_keep_queue_idle_edit_sends_abort_false` |
| Running edit: single Cancel, no Abort | 4 `ctrl_c_keep_queue_running_edit_sends_only_cancel_false` |
| Second Ctrl+C before ack exits | 4 `ctrl_c_keep_queue_second_before_ack_exits` |
| Rewind intercept still releases hold | 4 `ctrl_c_keep_queue_rewind_intercept_aborts_edit` |
| Do not change `busy()` / `cancellable_busy` | 4 |
| Headless `-p` stays `drop_queue: true` | no code (already) |
| Manual compact loop `maybe_start_next` untouched | 1 compact test; do not edit that tail |

`RecordingView::clear_input` must clear `input_text` or idle draft asserts are meaningless. Autocompact-in-turn is the running `Cancel(false)` path.
