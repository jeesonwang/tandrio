# Queue in-place edit Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Focused `e` keeps the queued row at its index; composer edits; Enter saves in place; drip-feed is held until save or Esc.

**Architecture:** Actor `queue_edit_hold: Option<String>` skips `start_next_queued` while set. `QueueBeginEdit` / `QueueAbortEdit` / `QueueEdit` mutate or release the hold. TUI `editing_queue` stashes the composer draft; `e` no longer emits `QueueTake`. Composer Enter/Esc while editing map to `QueueEdit` / `QueueAbortEdit`, not `Line` / rewind.

**Tech Stack:** Rust `shell` session actor + `nanobuild` TUI (`tui/app.rs`, `tui/overlays/queue.rs`, `session_ui/input.rs`). Headless `TuiView` tests and `crates/shell/tests/turn_loop.rs`.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-21-queue-edit-in-place-design.md`
- `e` does not send `QueueTake`; the row stays at its index; composer gets that row's full text.
- Stash the composer draft on `e`; restore on Esc, save, drop-row, Ctrl+C, `/new`. No `replaced draft` toast.
- While `queue_edit_hold` is `Some`, turn end must **not** `start_next_queued`.
- Composer Enter / idle Ctrl+Enter: `QueueEdit { drain: true }` then `maybe_start_next` if idle.
- Send now of the **editing** row: `QueueEdit { drain: false }` then `QueueSendNow` (do not start the FIFO head first).
- Ctrl+Enter while `running_prompt_id` is Some: `QueueEdit { drain: false }` then `QueueSteer`. Busy is `transcript.running_prompt_id()`, set by `set_queue`.
- Send now / `d` of a **different** row does not end the edit session; hold stays on the editing id.
- Save or Esc while still running: clear hold only (`drain` is a no-op while running); the later turn-end drip-feed uses today's path.
- Empty Enter: no save, no hold clear, no start.
- Skill save: only `original_input` changes; `kind` and `name` stay.
- Same-row `e` is noop. slash/@ dropdown Enter is not `QueueEdit`.
- `QueueEdit` on a leased row: no text change, **do not** clear hold, do not start.
- Do not copy Grok dirty-lock, EditConfirm, shared-queue hold-edit RPC, dual queue, or in-cell editing.
- Footer stays Unfocused `queued N`. Do not add `Enter save · Esc discard`.
- Keep `QueueTake` actor API; TUI `e` must not call it. NullView stays list-less.
- One cargo invocation, at most one TESTNAME. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer.

## File map

| File | Responsibility |
| --- | --- |
| `crates/shell/src/session/commands.rs` | `QueueBeginEdit` / `QueueAbortEdit` / `QueueEdit` |
| `crates/shell/src/session/handle.rs` | send helpers |
| `crates/shell/src/session/actor.rs` | `queue_edit_hold`, `maybe_start_next`, edit/abort, hold-on-remove |
| `crates/shell/tests/turn_loop.rs` | actor drip-feed / save / skill / lease tests |
| `crates/nanobuild/src/ui/input_event.rs` | `QueueBeginEdit` / `QueueAbortEdit` / `QueueEdit { .. then }` |
| `crates/nanobuild/src/tui/overlays/queue.rs` | `e` → `QueueBeginEdit`; `editing` suffix |
| `crates/nanobuild/src/tui/overlays/mod.rs` | unfocus on BeginEdit like today's Take |
| `crates/nanobuild/src/tui/app.rs` | `pub(crate) editing_queue` session, composer intercept, `set_queue` vanish |
| `crates/nanobuild/src/tui/transcript.rs` | `pub(crate) fn running_prompt_id(&self) -> Option<&str>` |
| `crates/nanobuild/src/session_ui/input.rs` | dispatch new events |
| `crates/nanobuild/src/session_ui_tests.rs` | exhaustive `SessionCommand` matches compile |

---

### Task 1: Actor hold + QueueBeginEdit / Abort / Edit

**Files:**
- Modify: `crates/shell/src/session/commands.rs`
- Modify: `crates/shell/src/session/handle.rs`
- Modify: `crates/shell/src/session/actor.rs`
- Modify: `crates/shell/tests/turn_loop.rs`
- Modify: `crates/nanobuild/src/session_ui_tests.rs` (compile: add the three new commands to the existing ignore or-pattern next to `QueueRemove`)

**Interfaces:**
- Consumes: `queued: VecDeque<QueuedPrompt>`, `start_next_queued()`, `take_queued()`, `fail_queue()`, `row_is_leased()`, `queued_text()`, `first_line_truncated()`, `publish_queue_state()`
- Produces:

```rust
// commands.rs
QueueBeginEdit { prompt_id: String },
QueueAbortEdit,
QueueEdit { prompt_id: String, text: String, drain: bool },

// handle.rs
pub fn queue_begin_edit(&self, prompt_id: String) {
    self.send(SessionCommand::QueueBeginEdit { prompt_id });
}
pub fn queue_abort_edit(&self) {
    self.send(SessionCommand::QueueAbortEdit);
}
pub fn queue_edit(&self, prompt_id: String, text: String, drain: bool) {
    self.send(SessionCommand::QueueEdit { prompt_id, text, drain });
}

// actor.rs
queue_edit_hold: Option<String>,

fn maybe_start_next(&mut self) {
    if self.queue_edit_hold.is_none() && self.running.is_none() {
        self.start_next_queued();
    }
}
```

- [ ] **Step 1: Write the failing tests** in `crates/shell/tests/turn_loop.rs` after `queue_take_returns_text_and_decrements_count`.

Use the same `spawn_session` + `gated` + `wait_queue_state` pattern as the existing send-now test around line 2320. `gated_until_cancel` has a dummy release; for tests that need to **finish** the running turn, build `ScriptedResponse::Gated { started, release, events: vec![completed_event("from-c")] }` with a caller-owned `release: Arc<Notify>`.

```rust
#[tokio::test]
async fn queue_edit_hold_blocks_drip_feed_until_abort() {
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

    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;

    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    release_c.notify_one();
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    assert!(running.is_none(), "hold must skip start_next_queued");
    assert_eq!(queued[0].prompt_id, "A");
    assert_eq!(queued[0].text, "first-queued");

    h.send(SessionCommand::QueueAbortEdit);
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("abort while idle must start original head A");
}

#[tokio::test]
async fn queue_edit_saves_in_place_then_starts_head_when_idle() {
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
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueEdit {
        prompt_id: "A".into(),
        text: "edited-a".into(),
        drain: true,
    });
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("save while idle must start edited head");
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A") && queued.len() == 1
    })
    .await;
    assert_eq!(running.as_deref(), Some("A"));
    assert_eq!(queued[0].prompt_id, "B");
}

#[tokio::test]
async fn queue_edit_while_running_then_turn_end_starts_edited_head() {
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
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    h.send(SessionCommand::QueueEdit {
        prompt_id: "A".into(),
        text: "edited-a".into(),
        drain: true,
    });
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C")
            && queued.len() == 2
            && queued[0].text == "edited-a"
    })
    .await;
    assert_eq!(running.as_deref(), Some("C"));
    release_c.notify_one();
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("turn end after drained edit must start A");
}

#[tokio::test]
async fn queue_edit_non_head_starts_original_head() {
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
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "B".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueEdit {
        prompt_id: "B".into(),
        text: "edited-b".into(),
        drain: true,
    });
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("drain edit of B must start head A");
    let (_, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("A")
            && queued.iter().any(|row| row.prompt_id == "B" && row.text == "edited-b")
    })
    .await;
    assert_eq!(queued[0].prompt_id, "B");
}

#[tokio::test]
async fn queue_edit_skill_keeps_name() {
    let started_c = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started_c.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (s_tx, _s_rx) = oneshot::channel();
    h.send(SessionCommand::SkillPrompt {
        prompt_id: "S".into(),
        name: "review".into(),
        args: "src".into(),
        original_input: "/skill review src".into(),
        respond_to: s_tx,
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C")
            && queued.len() == 1
            && queued[0].kind == QueuedKind::Skill
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "S".into(),
    });
    h.send(SessionCommand::QueueEdit {
        prompt_id: "S".into(),
        text: "edited skill text".into(),
        drain: false,
    });
    let (_, queued) = wait_queue_state(&mut ev, |_, queued| {
        queued.len() == 1 && queued[0].text == "edited skill text"
    })
    .await;
    assert_eq!(queued[0].kind, QueuedKind::Skill);
    assert_eq!(queued[0].text, "edited skill text");
}

#[tokio::test]
async fn queue_edit_empty_text_keeps_hold() {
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
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    h.send(SessionCommand::QueueEdit {
        prompt_id: "A".into(),
        text: "   ".into(),
        drain: true,
    });
    release_c.notify_one();
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1
    })
    .await;
    assert!(running.is_none(), "whitespace edit must keep hold");
    assert_eq!(queued[0].text, "first-queued");
}

#[tokio::test]
async fn queue_edit_leased_does_not_clear_hold() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        completed_text("from-a"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let c_key = wait_running_key(&mut ev, "C").await;
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 1
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "A".into(),
    });
    h.send(SessionCommand::QueueSteer {
        prompt_id: "A".into(),
        expected_target: c_key.clone(),
    });
    wait_queue_snapshot(&mut ev, |_, queued| queued.len() == 1 && queued[0].inject).await;
    let lease = lease_pending(&h, c_key).await.expect("lease");
    wait_queue_snapshot(&mut ev, |_, queued| queued.len() == 1 && queued[0].leased).await;
    h.send(SessionCommand::QueueEdit {
        prompt_id: "A".into(),
        text: "edited-a".into(),
        drain: true,
    });
    let (_, queued) = wait_queue_state(&mut ev, |_, queued| queued.len() == 1).await;
    assert_eq!(queued[0].text, "first-queued", "leased QueueEdit must not rewrite");
    assert!(queued[0].leased);
    release_c.notify_one();
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 1
    })
    .await;
    assert!(running.is_none(), "leased QueueEdit must keep hold");
    assert_eq!(queued[0].prompt_id, "A");
    resolve_lease(&h, lease.lease_id, Vec::new(), SteerResolveReason::Cancelled);
}

#[tokio::test]
async fn queue_remove_held_id_clears_hold_and_starts_head() {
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
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "B".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueRemove {
        prompt_id: "B".into(),
    });
    timeout(Duration::from_secs(2), started_a.notified())
        .await
        .expect("removing the held row must start head A");
}

#[tokio::test]
async fn queue_edit_send_now_non_head_does_not_start_head_first() {
    let started_c = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    let started_b = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started_c.clone(),
            release: release_c.clone(),
            events: vec![completed_event("from-c")],
        },
        ScriptedResponse::Gated {
            started: started_b.clone(),
            release: Arc::new(Notify::new()),
            events: vec![completed_event("from-b")],
        },
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let (c_tx, _c_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "C".into(),
        text: "running".into(),
        route: FollowUpRoute::Queue,
        respond_to: c_tx,
    });
    timeout(Duration::from_secs(2), started_c.notified())
        .await
        .expect("C should start");
    let (a_tx, _a_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "A".into(),
        text: "first-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
    });
    let (b_tx, _b_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "B".into(),
        text: "second-queued".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
    });
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("C") && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueBeginEdit {
        prompt_id: "B".into(),
    });
    release_c.notify_one();
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.len() == 2
    })
    .await;
    h.send(SessionCommand::QueueEdit {
        prompt_id: "B".into(),
        text: "edited-b".into(),
        drain: false,
    });
    h.send(SessionCommand::QueueSendNow {
        prompt_id: "B".into(),
    });
    timeout(Duration::from_secs(2), started_b.notified())
        .await
        .expect("Send now of edited B must start B, not A");
    let (running, queued) = wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("B") && queued.len() == 1
    })
    .await;
    assert_eq!(running.as_deref(), Some("B"));
    assert_eq!(queued[0].prompt_id, "A");
}
```

- [ ] **Step 2: Run tests to verify they fail**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop queue_edit_hold_blocks_drip_feed_until_abort
```

Expected: FAIL compile (`QueueBeginEdit` missing) or FAIL assertion (A starts immediately).

Then one filter at a time for the other `queue_edit_*` names.

- [ ] **Step 3: Minimal implementation**

`commands.rs`: add the three variants next to `QueueTake`.

`handle.rs`: add the three send helpers.

`actor.rs`:
- Field `queue_edit_hold: Option<String>` in `SessionActor` and `new` (`None`).
- `maybe_start_next` as in Interfaces.
- Replace **turn-end** `self.start_next_queued()` at `handle_turn_finished` (~line 727) and compact-finish (~line 1315) with `self.maybe_start_next()`. Do **not** change `queue_send_now`'s idle `start_next_queued()` (Send now must still start that row).
- `fail_queue`: `self.queue_edit_hold = None` before drain (no `maybe_start_next`).
- `take_queued`: after `remove`, if `self.queue_edit_hold.as_deref() == Some(prompt_id)` { `self.queue_edit_hold = None`; } — callers that should drip-feed (`queue_remove`, `queue_take`) then `maybe_start_next()` after `publish_queue_state`.
- `queue_begin_edit(&mut self, prompt_id: String)`: if the row exists and `!row_is_leased`, `queue_edit_hold = Some(prompt_id)`. Else ignore.
- `queue_abort_edit(&mut self)`: `queue_edit_hold = None`; `maybe_start_next()`; `publish_queue_state()` if a start happened (always publish so TUI sees running).
- `queue_edit(&mut self, prompt_id: String, text: String, drain: bool)`:
  - `text.trim().is_empty()` → return (keep hold).
  - leased → return (keep hold).
  - missing row → if hold equals id, clear hold; if `drain` { `maybe_start_next()` }; return.
  - found: Prompt replace `text`; Skill replace **only** `original_input`; `publish_queue_state`; clear hold; if `drain` { `maybe_start_next()` }.
- `queue_send_now`: if `queue_edit_hold.as_deref() == Some(prompt_id.as_str())` { `queue_edit_hold = None`; } then today's send-now. Do not call `maybe_start_next` extra.
- Wire the three commands in **both** mailbox matches (~1183 and ~1413).

`session_ui_tests.rs`: every exhaustive `match cmd` that lists `QueueRemove | QueueReorder | QueueSendNow` must also list `QueueBeginEdit | QueueAbortEdit | QueueEdit`. Keep the `QueueTake` arm.

- [ ] **Step 4: Run tests to verify they pass**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop queue_edit
```

Expected: PASS (all `queue_edit_*` in that file). Then:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop queue_take
```

Expected: PASS (Take still works).

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/session/commands.rs crates/shell/src/session/handle.rs crates/shell/src/session/actor.rs crates/shell/tests/turn_loop.rs crates/nanobuild/src/session_ui_tests.rs
git commit -m "feat(shell): hold drip-feed while a queued row is edited"
```

---

### Task 2: TUI `e` session + composer save/Esc + `editing` suffix

**Files:**
- Modify: `crates/nanobuild/src/ui/input_event.rs`
- Modify: `crates/nanobuild/src/tui/overlays/queue.rs`
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/transcript.rs` (`pub(crate) fn running_prompt_id(&self) -> Option<&str>`)
- Modify: `crates/nanobuild/src/session_ui/input.rs`

**Interfaces:**
- Consumes: Task 1 `queue_begin_edit` / `queue_abort_edit` / `queue_edit`; `TuiView::set_input`; `slash_card_open()` / `mention_card_open()`; `try_handle_esc_policy`
- Produces:

```rust
pub struct QueueEditSession {
    pub prompt_id: String,
    pub original: String,
    pub stash: Option<String>,
}

pub enum QueueEditThen {
    None,
    SendNow,
    Steer,
}

// input_event.rs
QueueBeginEdit(String),
QueueAbortEdit,
QueueEdit {
    prompt_id: String,
    text: String,
    then: QueueEditThen,
},
```

TUI `e` must **not** emit `QueueTake`. Keep the `QueueTake` InputEvent variant for session_ui/tests.

- [ ] **Step 1: Write the failing tests** in `crates/nanobuild/src/tui/overlays/queue.rs` and `crates/nanobuild/src/tui/app.rs`.

Replace `queue_pane_e_emits_take` and `focused_e_unfocuses_without_hiding` (they expect `QueueTake`).

`queue.rs` handle_key test (next to existing `e` tests if any; otherwise add):

```rust
#[test]
fn e_emits_begin_edit_not_take() {
    let mut state = QueueState { selected: 0, focused: true };
    let queued = vec![item("a", "alpha"), item("b", "beta")];
    let event = handle_key(&mut state, key(KeyCode::Char('e')), ctx(&queued));
    assert!(matches!(event, Some(InputEvent::QueueBeginEdit(ref id)) if id == "a"));
}

#[test]
fn render_list_editing_suffix_covers_skill() {
    let mut skill = item("s", "/skill review");
    skill.kind = QueuedKind::Skill;
    let lines = render_list(&[skill], 40, false, 0, 0, 8, Some("s"));
    let text = line_text(&lines[1]);
    assert!(text.contains("editing"), "{text}");
    assert!(!text.contains("skill"), "{text}");
}
```

`app.rs` tests (near `focused_e_unfocuses_without_hiding`):

```rust
#[test]
fn e_stashes_draft_and_loads_row_without_take() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.set_input("old draft");
    assert!(matches!(
        v.handle_crossterm(key('e')),
        Some(InputEvent::QueueBeginEdit(ref id)) if id == "a"
    ));
    assert_eq!(v.input.buffer(), "alpha");
    assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    assert_eq!(v.queued.len(), 2);
}

#[test]
fn edit_enter_saves_in_place_and_restores_stash() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.set_input("old draft");
    let _ = v.handle_crossterm(key('e'));
    v.set_input("edited-a");
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueEdit { prompt_id, text, then: QueueEditThen::None })
            if prompt_id == "a" && text == "edited-a"
    ));
    assert_eq!(v.input.buffer(), "old draft");
    assert!(v.editing_queue.is_none());
}

#[test]
fn edit_esc_aborts_and_restores_stash_without_rewind() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.set_input("old draft");
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    let _ = v.handle_crossterm(key('e'));
    v.set_input("half-edited");
    assert!(matches!(
        v.handle_crossterm(key_code(KeyCode::Esc)),
        Some(InputEvent::QueueAbortEdit)
    ));
    assert_eq!(v.input.buffer(), "old draft");
    assert!(v.editing_queue.is_none());
}

#[test]
fn edit_empty_enter_is_noop() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    let _ = v.handle_crossterm(key('e'));
    v.set_input("   ");
    assert!(v.handle_crossterm(key_enter()).is_none());
    assert!(v.editing_queue.is_some());
}
```

`seed_two_queued` is `queued_view("a", "alpha")` and `queued_view("b", "beta")` with `running_prompt_id: Some("running")`.

- [ ] **Step 2: Run tests to verify they fail**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib e_emits_begin_edit_not_take
```

Expected: FAIL (`QueueBeginEdit` missing or `e` still `QueueTake`).

Run the other new test names one cargo invocation each.

- [ ] **Step 3: Minimal implementation**

`queue.rs`:
- `'e' | 'E'` → `unlocked_id(...).map(InputEvent::QueueBeginEdit)`
- `row_detail(item, editing: bool)`: if `editing` return `"editing"` **before** steering/skill.
- `render_list(..., editing_id: Option<&str>)` pass `editing_id == Some(item.prompt_id.as_str())` into `row_detail`.
- Update every `render_list(` call site (draw_at + tests) with the extra argument.

`overlays/mod.rs`: unfocus when event is `QueueBeginEdit(_) | QueueSendNow(_) | QueueTake(_)` (keep Take for safety).

`app.rs`:
- Field `pub(crate) editing_queue: Option<QueueEditSession>` on `TuiView`, init `None`.
- `TranscriptModel::running_prompt_id(&self) -> Option<&str>` (pub(crate) getter over the existing field). Ctrl+Enter busy check uses this, not `!queued.is_empty()`.
- After overlay `handle_key` returns `QueueBeginEdit(id)`:
  - if `editing_queue.as_ref().map(|s| s.prompt_id.as_str()) == Some(id.as_str())` → return `None` (same-row noop; list may unfocus).
  - else `begin_queue_edit(id)` then return the event.
- `begin_queue_edit`: find row in `self.queued`; outer stash stays if already editing another row, else stash current buffer if non-empty; `set_input(&row.text)`; store session.
- `handle_input_key` Enter (after Shift/Alt newline, after Ctrl+Enter, after `replace_pending`): if `editing_queue` is Some **and** `!slash_card_open() && !mention_card_open()`:
  - trim empty → `None`
  - else restore stash via `restore_queue_edit_stash()`, take session, return `QueueEdit { prompt_id, text, then: None }`
- `try_handle_esc_policy`: **before** arming clear/rewind, if `editing_queue.is_some() && !self.overlays.queue_focused()`: restore stash, clear session, return `EscPolicy::Handled(Some(InputEvent::QueueAbortEdit))`.
- `draw_at` `render_list(..., self.editing_queue.as_ref().map(|s| s.prompt_id.as_str()))`.
- Ctrl+C arm (~379): `restore_queue_edit_stash()` and `editing_queue = None` before `hide_queue`.
- `handle_input_key` / submit path: if the submitted line is `/new` (exact or with args), restore stash and clear session **before** returning `Line`.

`restore_queue_edit_stash`: `set_input(stash)` or `clear` if None; `cancel_esc_arm()`.

`session_ui/input.rs`:

```rust
InputEvent::QueueBeginEdit(prompt_id) => {
    self.handle.queue_begin_edit(prompt_id);
    None
}
InputEvent::QueueAbortEdit => {
    self.handle.queue_abort_edit();
    None
}
InputEvent::QueueEdit { prompt_id, text, then } => {
    let drain = matches!(then, QueueEditThen::None);
    self.handle.queue_edit(prompt_id.clone(), text, drain);
    match then {
        QueueEditThen::None => {}
        QueueEditThen::SendNow => self.handle.queue_send_now(prompt_id),
        QueueEditThen::Steer => {
            if let Some(expected_target) = self.running_key.clone() {
                self.handle.send(SessionCommand::QueueSteer {
                    prompt_id,
                    expected_target,
                });
            }
        }
    }
    None
}
```

Keep `QueueTake` arm.

- [ ] **Step 4: Run tests to verify they pass**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue
```

Expected: PASS, including rewritten `e` tests. Then:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib edit_enter_saves_in_place
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib edit_esc_aborts
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib edit_empty_enter
```

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/ui/input_event.rs crates/nanobuild/src/tui/overlays/queue.rs crates/nanobuild/src/tui/overlays/mod.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/session_ui/input.rs
git commit -m "feat(tui): edit queued rows in place from the composer"
```

---

### Task 3: Edges — same-row `e`, slash Enter, vanish, Send now, Ctrl+Enter, `d`

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/overlays/queue.rs` (only if slash test lives with handle_key)
- Modify: `crates/nanobuild/src/session_ui_tests.rs` only if a new UI-loop test is added; prefer headless `TuiView` tests

**Interfaces:**
- Consumes: Task 2 `editing_queue`, `QueueEditThen`, `begin_queue_edit`, `restore_queue_edit_stash`
- Produces: `set_queue` vanish/select-by-id; Send now / Ctrl+Enter follow-ups; slash/@ bypass

- [ ] **Step 1: Write the failing tests** in `app.rs`:

```rust
#[test]
fn e_same_row_twice_is_noop() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.set_input("old draft");
    let _ = v.handle_crossterm(key('e'));
    v.set_input("half-edited");
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    assert!(v.handle_crossterm(key('e')).is_none());
    assert_eq!(v.input.buffer(), "half-edited");
}

#[test]
fn e_other_row_keeps_outer_stash() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.set_input("old draft");
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    let _ = v.handle_crossterm(key('e'));
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    assert!(matches!(
        v.handle_crossterm(key('e')),
        Some(InputEvent::QueueBeginEdit(ref id)) if id == "b"
    ));
    let _ = v.handle_crossterm(key_code(KeyCode::Esc));
    assert_eq!(v.input.buffer(), "old draft");
}

#[test]
fn edit_slash_enter_is_not_queue_edit() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    let _ = v.handle_crossterm(key('e'));
    v.set_input("");
    v.handle_crossterm(key('/'));
    assert!(v.slash_card_open(), "typing / must open Commands");
    let event = v.handle_crossterm(key_enter());
    assert!(
        !matches!(event, Some(InputEvent::QueueEdit { .. })),
        "slash Enter must not QueueEdit: {event:?}"
    );
}

#[test]
fn set_queue_drops_editing_row_restores_stash_and_toasts() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.set_input("old draft");
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    let _ = v.handle_crossterm(key('e'));
    v.set_queue(&PromptQueueView {
        running_prompt_id: Some("running".into()),
        queued: vec![queued_view("a", "alpha")],
    });
    assert_eq!(v.input.buffer(), "old draft");
    assert!(v.editing_queue.is_none());
    let _ = v.draw();
    assert!(
        buffer_has(&v, "queued prompt is no longer in the queue"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn set_queue_running_edited_id_does_not_toast() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    v.set_input("old draft");
    let _ = v.handle_crossterm(key('e'));
    v.set_input("edited-a");
    let _ = v.handle_crossterm(key_enter());
    v.set_queue(&PromptQueueView {
        running_prompt_id: Some("a".into()),
        queued: vec![queued_view("b", "beta")],
    });
    assert_eq!(v.input.buffer(), "old draft");
    let _ = v.draw();
    assert!(
        !buffer_has(&v, "queued prompt is no longer in the queue"),
        "{}",
        v.test_backend()
    );
}

#[test]
fn send_now_editing_row_emits_edit_then_send_now() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    let _ = v.handle_crossterm(key('e'));
    v.set_input("edited-a");
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueEdit {
            ref prompt_id,
            ref text,
            then: QueueEditThen::SendNow
        }) if prompt_id == "a" && text == "edited-a"
    ));
}

#[test]
fn edit_ctrl_enter_steers_when_busy() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    let _ = v.handle_crossterm(key('e'));
    v.set_input("edited-a");
    assert!(matches!(
        v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL)),
        Some(InputEvent::QueueEdit { then: QueueEditThen::Steer, .. })
    ));
}

#[test]
fn delete_editing_row_restores_stash() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.set_input("old draft");
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    let _ = v.handle_crossterm(key('e'));
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    assert!(matches!(
        v.handle_crossterm(key('d')),
        Some(InputEvent::QueueRemove(ref id)) if id == "a"
    ));
    assert_eq!(v.input.buffer(), "old draft");
    assert!(v.editing_queue.is_none());
}

#[test]
fn send_now_other_row_keeps_edit_session() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.set_input("old draft");
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    let _ = v.handle_crossterm(key('e'));
    v.set_input("half-edited");
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    assert!(matches!(
        v.handle_crossterm(key_enter()),
        Some(InputEvent::QueueSendNow(ref id)) if id == "b"
    ));
    assert_eq!(v.input.buffer(), "half-edited");
    assert_eq!(
        v.editing_queue.as_ref().map(|s| s.prompt_id.as_str()),
        Some("a")
    );
}

#[test]
fn delete_other_row_keeps_edit_session() {
    let mut v = TuiView::headless_for_test(80, 24);
    seed_two_queued(&mut v);
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.set_input("old draft");
    v.overlays.queue.as_mut().expect("pane").selected = 0;
    let _ = v.handle_crossterm(key('e'));
    v.set_input("half-edited");
    v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    v.overlays.queue.as_mut().expect("pane").selected = 1;
    assert!(matches!(
        v.handle_crossterm(key('d')),
        Some(InputEvent::QueueRemove(ref id)) if id == "b"
    ));
    assert_eq!(v.input.buffer(), "half-edited");
    assert_eq!(
        v.editing_queue.as_ref().map(|s| s.prompt_id.as_str()),
        Some("a")
    );
}
```

Slash open path is `handle_crossterm(key('/'))` (see `slash_yields_unfocused_queue_and_restores`). Toast assert is `draw` + `buffer_has`, same as other TUI toast tests.

- [ ] **Step 2: Run one failing test**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib e_same_row_twice_is_noop
```

Expected: FAIL (second `e` reloads original / clobbers stash).

- [ ] **Step 3: Minimal implementation**

- Same-row `e`: already specified in Task 2; if Task 2 returned `None` but reset composer, fix here.
- Other-row `e`: `begin_queue_edit` must **keep** `editing_queue.stash` from the first `e`, only replace `prompt_id` / `original` / composer text. Do not `maybe_start_next` (actor `QueueBeginEdit` overwrites hold).
- Slash/@: Enter intercept in `handle_input_key` only when `!slash_card_open() && !mention_card_open()`. Ctrl+Enter already no-ops in `steer_submit_from_composer` when those cards are open — keep that.
- `set_queue`: after applying today's auto-show / hide:
  ```rust
  if let Some(session) = self.editing_queue.as_ref() {
      let id = session.prompt_id.as_str();
      if view.queued.iter().any(|row| row.prompt_id == id) {
          if let Some(pane) = self.overlays.queue.as_mut() {
              if let Some(idx) = view.queued.iter().position(|row| row.prompt_id == id) {
                  pane.selected = idx;
              }
          }
      } else if view.running_prompt_id.as_deref() == Some(id) {
          self.restore_queue_edit_stash();
          self.editing_queue = None;
      } else {
          self.restore_queue_edit_stash();
          self.editing_queue = None;
          self.toast("queued prompt is no longer in the queue", Duration::from_secs(2));
      }
  }
  ```
  Use the actual `set_queue` parameter name (`queue` / `view`). Do not toast on the running-id branch.
- Overlay `QueueSendNow` while `editing_queue.prompt_id` matches: in `TuiView` after overlay handle_key, rewrite to `QueueEdit { text: composer, then: SendNow }` and restore stash / clear session (same as save). `then: SendNow` maps to actor `drain: false`.
- Overlay `QueueSendNow` of a **different** id while editing: pass through today's `QueueSendNow`; do **not** clear `editing_queue`.
- Composer Ctrl+Enter while editing: if `self.transcript.running_prompt_id().is_some()` → `QueueEdit { then: Steer }` (`drain: false`); else `then: None` (`drain: true`). Empty trim → None. `seed_two_queued` sets `running_prompt_id: Some("running")`, so `edit_ctrl_enter_steers_when_busy` must see Steer.
- Overlay `d` / `QueueRemove` of editing id: restore stash, clear `editing_queue` (actor Task 1 already clears hold).
- Overlay `d` of a **different** id: do **not** clear `editing_queue`.

- [ ] **Step 4: Run tests**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib e_same_row_twice_is_noop
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib e_other_row_keeps_outer_stash
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib edit_slash_enter
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib set_queue_drops_editing_row
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib set_queue_running_edited_id
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib send_now_editing_row
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib edit_ctrl_enter_steers
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib delete_editing_row_restores_stash
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib send_now_other_row_keeps_edit_session
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib delete_other_row_keeps_edit_session
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue
```

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/overlays/queue.rs crates/nanobuild/src/tui/overlays/mod.rs
git commit -m "fix(tui): queue-edit slash, vanish, and send-now edges"
```

Only stage files you actually changed.

---

## Spec coverage

| Spec | Task |
| --- | --- |
| `e` not Take; row stays; composer loads text | 2 |
| stash draft; restore on Esc/save/drop/Ctrl+C/`/new` | 2, 3 |
| hold blocks `start_next_queued` | 1 |
| save/Esc idle → `start_next_queued` head | 1 |
| save/Esc while running → clear hold only | 1 |
| empty Enter keep hold | 1, 2 |
| Skill `name` unchanged | 1 |
| same-row `e` noop | 3 |
| slash/@ Enter not QueueEdit | 3 |
| leased QueueEdit keep hold | 1 |
| cannot enqueue while editing | 2 |
| Send now of editing row: `drain: false` then send now | 1, 3 |
| Send now / `d` of another row keeps edit session | 3 |
| `d` of editing row restores stash | 3 |
| TUI busy via `running_prompt_id()` | 2, 3 |
| `editing_queue` is `pub(crate)` | 2 |
| vanish toast vs running-id no toast | 3 |
| `editing` suffix | 2 |
| footer stays Unfocused | 2 (no footer change) |
| NullView / keep QueueTake API | 1, 2 |
