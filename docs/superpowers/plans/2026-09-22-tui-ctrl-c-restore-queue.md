# Ctrl+C restore queued text Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** On Ctrl+C, splice the wait-queue rows the actor actually drops into the composer and wait for Enter. Do not auto-start the next row.

**Architecture:** `SessionCommand::Cancel` grows `quiet_drop`. After steer-lease settlement, a quiet drop returns `Vec<RestoredQueueItem>` on the existing oneshot (loud drops return an empty vec and still call `fail_queue`). The UI does not read `PromptQueueState` to build that text. It freezes the composer (`S0`), the editing prompt id, and the stash, then applies `plan_restore` when that oneshot completes. Manual compact still loud-drops and, if an edit is in progress, puts the stash back first.

**Tech Stack:** Rust `shell` session actor + `nanobuild` session_ui / TUI. No new crates.

**Spec:** [2026-09-22-tui-ctrl-c-restore-queue-design.md](../specs/2026-09-22-tui-ctrl-c-restore-queue-design.md). Read the copy in this commit before coding. This plan replaces the idle/running Ctrl+C behavior in `2026-09-21-tui-ctrl-c-keep-queue.md`. Do not edit that older plan.

## Global Constraints

- Spec file: `docs/superpowers/specs/2026-09-22-tui-ctrl-c-restore-queue-design.md`
- Splice text comes only from the actor's quiet-drop batch (`prompt_id` + full text, drop order). A row removed as `TurnOutcome::Steered` is not in the batch. Prompt body or Skill `original_input`. Not the 80-character preview.
- Join: trim each segment, skip a segment whose trim is empty, join the rest with one `\n`. Keep newlines inside a segment.
- Do not `send_prompt` / `take_input` as part of the splice. Do not auto-start. `complete_running_turn` still does not `maybe_start_next` for any `Cancel`.
- Quiet drop: oneshot `TurnOutcome::Cancelled`, clear `queue_edit_hold`, no `SkillInvocationUpdated`. Loud drop (`quiet_drop: false`): today's `fail_queue`, including the Skill cancelled event, and the cancel oneshot carries an empty vec.
- `quiet_drop` is ignored when `drop_queue` is false. Two `Cancel { drop_queue: true }` values stay priority 1; the one already pending wins, whichever `quiet_drop` it has.
- Manual `/compact` Ctrl+C: `quiet_drop: false`, do not splice the queue. If editing, `set_input(stash)` or `clear_input` before the Cancel. `/new`, `/exit`, Shutdown, Delete, headless `-p`: `quiet_drop: false`, do not change the composer.
- Permission-card `n` / `PermissionDecision::Deny` stays on `Finish`. Do not change it.
- Send now stays `QueueSendNow`. Esc-save, `d`, and mention-chip rebuild stay unchanged. Do not edit `InputBox::set_text`.
- While a quiet-drop oneshot is in flight, do not `set_input`. If the composer is still `S0` when it arrives, apply the full join. If the user typed or submitted, keep that text, append restored rows that are not the in-progress edit, then append `edit_stash` once when an edit was in progress. Each `prompt_id` once. The stash is its own segment.
- A `drop_queue` cancel on a running turn is one episode from accept until its oneshots are sent. Cutoff and the restore batch belong to that episode and are cleared together on that completion path. The first drain must not clear the cutoff. A second `Cancel` in the same episode does not open another one. Prompt/Skill that arrive during the episode are not enqueued. On a quiet episode their full text is appended to the batch (so Enter during the wait is not cancelled with the text dropped); their own oneshot is `Cancelled`. Manual compact does not arm this episode.
- Running Ctrl+C stores that oneshot as the exit ack (second Ctrl+C returns 1 and must not `set_input`). Idle Ctrl+C waits for the same kind of oneshot but does not arm the exit ack, does not `set_cancelling`, and a second Ctrl+C during the wait does not exit and does not send another Cancel.
- Do not set `queue_prev_len` to 0 in the Ctrl+C key handler. The list disappears on the next empty `PromptQueueState`.
- One cargo invocation per step, at most one test filter. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. Never `cargo test --workspace`. Never `cargo test --bin nanobuild`. Never `cargo test -p nanobuild --test session_ui_tests` (`session_ui_tests` is a `#[cfg(test)]` module of the lib).
- If cargo reports a stale `shell` rlib, touch `crates/shell/src/session/actor.rs` and rerun the same command with `CARGO_INCREMENTAL=0`. Do not commit that touch.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer. Do not stage this plan in an implementation commit.

## File map

| File | Responsibility |
| --- | --- |
| `crates/shell/src/session/commands.rs` | `RestoredQueueItem`; `Cancel.quiet_drop`; oneshot payload `Vec<RestoredQueueItem>`; `PendingTurnTransition::Cancel` carries `quiet_drop` |
| `crates/shell/src/session/mod.rs` | `RunningTurn.cancel_acks` payload |
| `crates/shell/src/lib.rs` | re-export `RestoredQueueItem` |
| `crates/shell/src/session/actor.rs` | quiet drain after lease settlement; one cancel episode holds cutoff and the restore batch until the acks are sent |
| `crates/shell/tests/turn_loop.rs` | quiet-drop behavior tests; update `PendingTurnTransition::Cancel` literals in `pending_transition_merge_is_monotonic` |
| Every other `SessionCommand::Cancel {` literal | add `quiet_drop: false` (list in Task 1) |
| `crates/nanobuild/src/session_ui/restore.rs` | pure `plan_restore` / `apply_planned_restore` |
| `crates/nanobuild/src/ui/snapshots.rs` | `PromptQueueView.unconfirmed` |
| `crates/nanobuild/src/ui/input_event.rs` | `CtrlC` gains `editing_prompt_id` and `edit_stash` |
| `crates/nanobuild/src/ui/session_view.rs` | `input_text` |
| `crates/nanobuild/src/session_ui/runtime.rs` | `CancelWait` replaces a bare `Receiver<()>` |
| `crates/nanobuild/src/session_ui/input.rs` | Ctrl+C order from spec §4.1 |
| `crates/nanobuild/src/session_ui/session_ops.rs` | loud vs quiet cancel helpers |
| `crates/nanobuild/src/session_ui/event_loop.rs` | apply the batch when the oneshot completes; do not drop it on `TurnEnded` |
| `crates/nanobuild/src/session_ui/commands.rs` | note unconfirmed prompt ids |
| `crates/nanobuild/src/session_ui/overlay_build.rs` | note unconfirmed skill ids |
| `crates/nanobuild/src/tui/app.rs` | Ctrl+C records the edit and does not restore the stash first |
| `crates/nanobuild/src/headless.rs` | `quiet_drop: false`; oneshot payload only, no splice |
| `crates/nanobuild/src/session_ui_tests.rs` | fake actors send `Vec::new()`; Ctrl+C tests from spec §5 |

---

### Task 1: Actor returns the rows a quiet cancel actually drops

**Files:**
- Modify: `crates/shell/src/session/commands.rs`
- Modify: `crates/shell/src/session/mod.rs` (`RunningTurn.cancel_acks`)
- Modify: `crates/shell/src/lib.rs`
- Modify: `crates/shell/src/session/actor.rs`
- Modify: `crates/shell/tests/turn_loop.rs`
- Modify every `SessionCommand::Cancel` literal listed below
- Modify: `crates/nanobuild/src/headless.rs`, `crates/nanobuild/src/session_ui/session_ops.rs`, `crates/nanobuild/src/session_ui/runtime.rs`, `crates/nanobuild/src/session_ui_tests.rs` only enough to compile (`quiet_drop: false`, `Vec<RestoredQueueItem>`). Do not change Ctrl+C product behavior in this task.

**Interfaces:**
- Consumes: `queued_text`, `fail_queue`, `complete_queued`, `resolve_steer_lease`, `close_admission`, `has_active_lease_for_running`
- Produces:
  - `shell::RestoredQueueItem { prompt_id: String, text: String }`
  - `SessionCommand::Cancel { drop_queue: bool, quiet_drop: bool, respond_to: oneshot::Sender<Vec<RestoredQueueItem>> }`
  - `PendingTurnTransition::Cancel { drop_queue: bool, quiet_drop: bool }` (same priority numbers as today)
  - `RunningTurn.cancel_acks: Vec<oneshot::Sender<Vec<RestoredQueueItem>>>`

- [ ] **Step 1: Change the cancel payload and keep today's loud behavior**

In `commands.rs`, add:

```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredQueueItem {
    pub prompt_id: String,
    pub text: String,
}
```

Change `SessionCommand::Cancel` to:

```rust
    Cancel {
        drop_queue: bool,
        quiet_drop: bool,
        respond_to: oneshot::Sender<Vec<RestoredQueueItem>>,
    },
```

Change `PendingTurnTransition::Cancel { drop_queue: bool }` to `Cancel { drop_queue: bool, quiet_drop: bool }`. Priority arms become:

```rust
            Self::Cancel { drop_queue: true, .. } => 1,
            Self::QueueSendNow { .. } => 2,
            Self::Cancel { drop_queue: false, .. } => 3,
```

Export `RestoredQueueItem` from `session/mod.rs` `pub use commands::` and from `lib.rs` `pub use session::`.

Change `RunningTurn.cancel_acks` to `Vec<oneshot::Sender<Vec<RestoredQueueItem>>>`.

Add `quiet_drop: false` to every existing `SessionCommand::Cancel { ... }` literal in:

- `crates/shell/tests/turn_loop.rs`
- `crates/shell/tests/cancel.rs`
- `crates/shell/tests/extension_ops.rs`
- `crates/shell/tests/extensions_e2e.rs`
- `crates/shell/tests/mcp_lifecycle.rs`
- `crates/shell/tests/agents_md_discovery.rs`
- `crates/shell/tests/session_tui_events.rs`
- `crates/shell/tests/subscribe.rs`
- `crates/nanobuild/src/headless.rs`
- `crates/nanobuild/src/session_ui/session_ops.rs` (`handle_ctrl_c`, `wait_cancel_ack`, `request_cancel`)

Update destructuring:

- `actor.rs` `SessionCommand::Cancel { drop_queue, respond_to }` (the main loop and `run_manual_compact`) to also bind `quiet_drop`.
- `PendingTurnTransition::Cancel { drop_queue: true }` / `drop_queue: false` in `apply_resolved_target` and `complete_running_turn` to `{ drop_queue: true, quiet_drop }` / `{ drop_queue: false, .. }`.
- `turn_loop.rs` `pending_transition_merge_is_monotonic`: both `Cancel` values get `quiet_drop: false`, and the local `rank` match uses `..`.

Change `cancel_ack` / `wait_cancel_ack` / `request_cancel` / `handle_ctrl_c` receivers from `oneshot::Receiver<()>` to `oneshot::Receiver<Vec<shell::RestoredQueueItem>>`. `headless.rs` local `cancel_ack` uses the same payload and still ignores the vec.

In `session_ui_tests.rs`, every `respond_to.send(())` that sits in a `SessionCommand::Cancel` arm becomes `respond_to.send(Vec::new())`. Do not change `open_tx.send(())` latches. Those arms are at the `spawn_idle_handle_at` / `spawn_latched_handle_at` helpers and the other fake mailboxes that already match `SessionCommand::Cancel { respond_to, .. }`.

`handle_cancel` still calls `fail_queue` for every `drop_queue: true`. Ack sends become `respond_to.send(Vec::new())` / `ack.send(Vec::new())` in `cancel_running`, `complete_running_turn`, `shutdown_running`, and the end of `run_manual_compact`. Behavior of `quiet_drop: true` is still loud until Step 3; the new tests in Step 2 must fail on the returned vec or on a Skill event.

- [ ] **Step 2: Compile the mechanical change**

Run:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo check -p shell --tests --offline
```

Expected: exit 0.

Then:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo check -p nanobuild --offline --lib
```

Expected: exit 0. `ctrl_c_keep_queue_*` behavior is unchanged.

- [ ] **Step 3: Write the failing quiet-drop tests**

Add these tests to `crates/shell/tests/turn_loop.rs`. Reuse `spawn_session`, `send_prompt`, `gated_until_cancel`, `wait_queue_state`, `wait_queue_full`, `wait_running_key`, `lease_pending`, `resolve_lease`, `timeout`, and `SteerResolveReason` already in that file. Import `RestoredQueueItem`.

```rust
#[tokio::test]
async fn quiet_drop_returns_mailbox_prompt_not_yet_observed() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let running_rx = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R should start");
    let _ = wait_running_key(&mut ev, "R").await;

    let queued_rx = send_prompt(&h, "A", "alpha\nbeta-tail", FollowUpRoute::Queue);
    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    let batch = timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("quiet ack")
        .unwrap();
    assert_eq!(
        batch,
        vec![RestoredQueueItem {
            prompt_id: "A".into(),
            text: "alpha\nbeta-tail".into(),
        }]
    );
    assert_eq!(
        timeout(Duration::from_secs(2), queued_rx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    assert_eq!(
        timeout(Duration::from_secs(5), running_rx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_skill_omits_invocation_event() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let _running = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R should start");
    let _ = wait_running_key(&mut ev, "R").await;

    let (skill_tx, skill_rx) = oneshot::channel();
    h.send(SessionCommand::SkillPrompt {
        prompt_id: "S".into(),
        name: "review".into(),
        args: "src".into(),
        original_input: "/skill review src\nmore".into(),
        respond_to: skill_tx,
    });
    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    let batch = timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("quiet ack")
        .unwrap();
    assert_eq!(
        batch,
        vec![RestoredQueueItem {
            prompt_id: "S".into(),
            text: "/skill review src\nmore".into(),
        }]
    );
    assert_eq!(
        timeout(Duration::from_secs(2), skill_rx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    let mut saw_skill = false;
    while let Ok(Some(event)) = timeout(Duration::from_millis(100), ev.recv()).await {
        if matches!(event, SessionEvent::SkillInvocationUpdated { .. }) {
            saw_skill = true;
        }
    }
    assert!(!saw_skill, "quiet drop must not emit SkillInvocationUpdated");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_loud_still_emits_skill_cancelled_and_empty_ack() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let _running = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R should start");
    let _ = wait_running_key(&mut ev, "R").await;
    let (skill_tx, skill_rx) = oneshot::channel();
    h.send(SessionCommand::SkillPrompt {
        prompt_id: "S".into(),
        name: "review".into(),
        args: "src".into(),
        original_input: "/skill review".into(),
        respond_to: skill_tx,
    });
    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    let batch = timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("loud ack")
        .unwrap();
    assert!(batch.is_empty());
    assert_eq!(
        timeout(Duration::from_secs(2), skill_rx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    let mut saw_skill = false;
    while let Ok(Some(event)) = timeout(Duration::from_millis(200), ev.recv()).await {
        if matches!(
            event,
            SessionEvent::SkillInvocationUpdated { prompt_id, .. } if prompt_id == "S"
        ) {
            saw_skill = true;
        }
    }
    assert!(saw_skill, "loud drop must keep the skill cancelled event");
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_omits_steered_row_and_prompt_sent_after_cancel() {
    let started = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![gated_until_cancel(started.clone())]).await;
    let mut ev = h.subscribe().unwrap();
    let _running = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("R should start");
    let key = wait_running_key(&mut ev, "R").await;
    let a_rx = send_prompt(&h, "A", "wait-a", FollowUpRoute::Queue);
    let b_rx = send_prompt(
        &h,
        "B",
        "steer-b",
        FollowUpRoute::SteerCurrent {
            expected_target: key.clone(),
        },
    );
    wait_queue_snapshot(&mut ev, |_, queued| {
        queued.len() == 2 && queued[1].prompt_id == "B" && queued[1].inject
    })
    .await;
    let lease = lease_pending(&h, key.clone())
        .await
        .expect("B should lease");
    wait_queue_full(&mut ev, |_, _, queued| {
        queued.iter().any(|row| row.prompt_id == "B" && row.leased)
    })
    .await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    wait_queue_full(&mut ev, |_, running_key, queued| {
        running_key.is_none()
            && queued.iter().any(|row| row.prompt_id == "A")
            && queued.iter().any(|row| row.prompt_id == "B" && row.leased)
    })
    .await;

    let (late_tx, late_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "L".into(),
        text: "late".into(),
        route: FollowUpRoute::Queue,
        respond_to: late_tx,
    });
    assert_eq!(
        timeout(Duration::from_secs(2), late_rx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled,
        "a prompt sent after Cancel must not stay queued"
    );

    resolve_lease(
        &h,
        lease.lease_id,
        vec!["B".into()],
        SteerResolveReason::Cancelled,
    );
    let batch = timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("quiet ack after lease resolve")
        .unwrap();
    assert_eq!(
        batch,
        vec![
            RestoredQueueItem {
                prompt_id: "A".into(),
                text: "wait-a".into(),
            },
            RestoredQueueItem {
                prompt_id: "L".into(),
                text: "late".into(),
            },
        ]
    );
    assert_eq!(
        timeout(Duration::from_secs(2), a_rx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    assert_eq!(
        timeout(Duration::from_secs(2), b_rx).await.unwrap().unwrap(),
        TurnOutcome::Steered {
            target_prompt_id: "R".into(),
        }
    );
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_submit_while_worker_still_running_restores_text() {
    let started_r = Arc::new(Notify::new());
    let pause_at = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let started_n = Arc::new(Notify::new());
    let release_n = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_r.clone()),
        ScriptedResponse::Gated {
            started: started_n.clone(),
            release: release_n.clone(),
            events: vec![completed_event("from-n")],
        },
    ])
    .await;
    h.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: None,
        after_empty_lease: Some(pause_at.clone()),
        resume: resume.clone(),
    }));
    let mut ev = h.subscribe().unwrap();
    let _running = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), pause_at.notified())
        .await
        .expect("worker should pause before the sampler, with no active lease");
    let _ = wait_running_key(&mut ev, "R").await;
    let _a = send_prompt(&h, "A", "wait-a", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("R") && queued.len() == 1
    })
    .await;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    let (late_tx, late_rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "L".into(),
        text: "late-text".into(),
        route: FollowUpRoute::Queue,
        respond_to: late_tx,
    });
    assert_eq!(
        timeout(Duration::from_secs(2), late_rx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled,
        "L must be finished while the worker is still paused"
    );
    resume.notify_one();
    let batch = timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("quiet ack")
        .unwrap();
    assert_eq!(
        batch,
        vec![
            RestoredQueueItem {
                prompt_id: "A".into(),
                text: "wait-a".into(),
            },
            RestoredQueueItem {
                prompt_id: "L".into(),
                text: "late-text".into(),
            },
        ]
    );
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.is_empty()
    })
    .await;
    h.set_inject_test_pause(None);

    let n_rx = send_prompt(&h, "N", "next", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_n.notified())
        .await
        .expect("the episode must be clear so N can start");
    release_n.notify_one();
    assert!(matches!(
        timeout(Duration::from_secs(2), n_rx).await.unwrap().unwrap(),
        TurnOutcome::Completed { .. }
    ));
    h.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn quiet_drop_second_cancel_clears_cutoff_with_the_episode() {
    let started_r = Arc::new(Notify::new());
    let pause_at = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let started_n = Arc::new(Notify::new());
    let release_n = Arc::new(Notify::new());
    let (h, _, _) = spawn_session(vec![
        gated_until_cancel(started_r.clone()),
        ScriptedResponse::Gated {
            started: started_n.clone(),
            release: release_n.clone(),
            events: vec![completed_event("from-n")],
        },
    ])
    .await;
    h.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: None,
        after_empty_lease: Some(pause_at.clone()),
        resume: resume.clone(),
    }));
    let mut ev = h.subscribe().unwrap();
    let _running = send_prompt(&h, "R", "running", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), pause_at.notified())
        .await
        .expect("worker should pause with no active lease");
    let _ = wait_running_key(&mut ev, "R").await;
    let _a = send_prompt(&h, "A", "wait-a", FollowUpRoute::Queue);
    wait_queue_state(&mut ev, |running, queued| {
        running.as_deref() == Some("R") && queued.len() == 1
    })
    .await;

    let (first_tx, first_rx) = oneshot::channel();
    let (second_tx, second_rx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: first_tx,
    });
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: second_tx,
    });
    resume.notify_one();
    let want = vec![RestoredQueueItem {
        prompt_id: "A".into(),
        text: "wait-a".into(),
    }];
    assert_eq!(
        timeout(Duration::from_secs(2), first_rx).await.unwrap().unwrap(),
        want
    );
    assert_eq!(
        timeout(Duration::from_secs(2), second_rx).await.unwrap().unwrap(),
        want,
        "the second Cancel must not replace the episode with an empty drain"
    );
    wait_queue_state(&mut ev, |running, queued| {
        running.is_none() && queued.is_empty()
    })
    .await;
    h.set_inject_test_pause(None);
    let n_rx = send_prompt(&h, "N", "next", FollowUpRoute::Queue);
    timeout(Duration::from_secs(2), started_n.notified())
        .await
        .expect("cutoff must not stay set after the episode completes");
    release_n.notify_one();
    assert!(matches!(
        timeout(Duration::from_secs(2), n_rx).await.unwrap().unwrap(),
        TurnOutcome::Completed { .. }
    ));
    h.send(SessionCommand::Shutdown);
}
```

`InjectTestPause::after_empty_lease` blocks the worker before sampling and does not insert an active lease, so `handle_cancel` drains immediately while `TurnFinished` cannot arrive until `resume`. Send `L` or the second `Cancel` before `resume`. `started_r` is only there to build `gated_until_cancel`.

Also extend `pending_transition_merge_is_monotonic` with:

```rust
    assert_eq!(
        merge_pending_transition(
            Some(PendingTurnTransition::Cancel {
                drop_queue: true,
                quiet_drop: true,
            }),
            PendingTurnTransition::Cancel {
                drop_queue: true,
                quiet_drop: false,
            },
        ),
        PendingTurnTransition::Cancel {
            drop_queue: true,
            quiet_drop: true,
        }
    );
```

- [ ] **Step 4: Run the new tests and confirm they fail**

Run:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop -- quiet_drop_
```

Expected: FAIL. `quiet_drop_returns_mailbox_prompt_not_yet_observed` gets an empty vec, or `quiet_drop_submit_while_worker_still_running_restores_text` leaves `L` out of the batch / fails to start `N`. Do not fix production code in this step.

- [ ] **Step 5: Drain quietly once, after lease settlement**

On `SessionActor`, next to `queue_edit_hold`:

```rust
struct CancelEpisode {
    quiet: bool,
    drained: bool,
    restore: Vec<RestoredQueueItem>,
}

cancel_episode: Option<CancelEpisode>,
```

Initialize `cancel_episode` to `None` in `SessionActor::new`. There is no separate `cancel_cutoff` flag. The episode being `Some` is the cutoff.

```rust
    fn begin_cancel_episode(&mut self, quiet: bool) {
        if self.cancel_episode.is_none() {
            self.cancel_episode = Some(CancelEpisode {
                quiet,
                drained: false,
                restore: Vec::new(),
            });
        }
    }

    fn quiet_drop_queue(&mut self) -> Vec<RestoredQueueItem> {
        self.queue_edit_hold = None;
        let drained: Vec<_> = self.queued.drain(..).collect();
        let mut restored = Vec::with_capacity(drained.len());
        for queued in drained {
            restored.push(RestoredQueueItem {
                prompt_id: queued.prompt_id.clone(),
                text: queued_text(&queued),
            });
            let _ = queued.respond_to.send(TurnOutcome::Cancelled);
        }
        restored
    }

    fn drain_cancel_episode(&mut self, quiet: bool) {
        if self.cancel_episode.is_none()
            || self.cancel_episode.as_ref().is_some_and(|episode| episode.drained)
        {
            return;
        }
        let mut batch = if quiet {
            self.quiet_drop_queue()
        } else {
            self.fail_queue(TurnOutcome::Cancelled);
            Vec::new()
        };
        let episode = self.cancel_episode.as_mut().expect("episode");
        batch.append(&mut episode.restore);
        episode.restore = batch;
        episode.drained = true;
    }

    fn finish_cancel_episode(&mut self) -> Vec<RestoredQueueItem> {
        self.cancel_episode
            .take()
            .map(|episode| episode.restore)
            .unwrap_or_default()
    }

    fn capture_submit_during_episode(
        &mut self,
        prompt_id: String,
        text: String,
        respond_to: oneshot::Sender<TurnOutcome>,
    ) -> bool {
        let Some(episode) = self.cancel_episode.as_mut() else {
            return false;
        };
        if episode.quiet && episode.restore.iter().all(|row| row.prompt_id != prompt_id) {
            episode.restore.push(RestoredQueueItem { prompt_id, text });
        }
        let _ = respond_to.send(TurnOutcome::Cancelled);
        true
    }
```

`drain_cancel_episode` must not clear the episode. `finish_cancel_episode` is the only clear, and it runs when the oneshots are sent.

`handle_prompt`: if `capture_submit_during_episode(prompt_id, text, respond_to)` returns true, return. Do not enqueue. Both `SkillPrompt` arms in the main loop do the same with `original_input` as the text. Do not call `complete_queued`, so there is no `SkillInvocationUpdated`.

`run_manual_compact` must not call `begin_cancel_episode`. Its `Cancel` arm still `fail_queue` / `drain` locally for `drop_queue` without leaving `cancel_episode` set, then pushes the ack. At the end of the compact function, send `Vec::new()` unless that local drain was quiet (compact Ctrl+C is loud, so the vec stays empty). `maybe_start_next` after compact still runs. A prompt that arrives in the compact loop after that drain is enqueued as today.

`handle_cancel(drop_queue, quiet_drop, respond_to)`:

- `let quiet_drop = drop_queue && quiet_drop;`
- `drop_queue == false` still clears `queue_edit_hold` only. No episode.
- `running.is_none()` and `drop_queue`: `begin_cancel_episode(quiet_drop)`, `drain_cancel_episode(quiet_drop)`, `publish_queue_state`, idle-cancel extensions, `respond_to.send(self.finish_cancel_episode())`. The episode is finished before the next mailbox command.
- `running.is_none()` and `!drop_queue`: publish, idle-cancel, `respond_to.send(Vec::new())`.
- `running.is_some()`: `close_admission()`, `merge_running_pending(PendingTurnTransition::Cancel { drop_queue, quiet_drop })`. If `drop_queue`, `begin_cancel_episode(quiet_drop)` (no-op when this turn already has an episode). If `drop_queue && !has_active_lease_for_running()`, `drain_cancel_episode(quiet_drop)` and `publish_queue_state()`. If `!drop_queue && !has_active_lease`, keep today's `clear_target`. Push `respond_to` onto `run.cancel_acks` and cancel the worker. Do not send the oneshot here, and do not finish the episode here.

`apply_resolved_target` for `Cancel { drop_queue: true, quiet_drop }` calls `drain_cancel_episode(*quiet_drop)` instead of `fail_queue`. Leave the `drop_queue: false` arm as `clear_target`.

`complete_running_turn`: the `Cancel { drop_queue: true, quiet_drop }` arm calls `drain_cancel_episode(*quiet_drop)` instead of `fail_queue`. Shutdown and Delete still call `fail_queue` directly and must not open an episode. When sending `run.cancel_acks`, call `finish_cancel_episode` once and clone that vec to each ack. Do that before the shutdown/delete tail's second `fail_queue`.

`shutdown_running`'s ack loop also uses one `finish_cancel_episode()`.

Do not change `resolve_steer_lease`'s persisted-row removal. Steered rows leave before `apply_resolved_target`, so they are already gone when the episode drains.

A prompt already in the mailbox ahead of `Cancel` is processed first, queued, and then included in the drain. A prompt processed while the episode is open is not queued: `capture_submit_during_episode` appends it to `restore` when `quiet` is true. `drain_cancel_episode` appends that vec after the drained rows, so the order is queued rows, then submits that arrived before the drain, then submits that arrive after the drain and before `finish_cancel_episode`. After finish, the next Prompt starts or queues normally.

- [ ] **Step 6: Re-run the quiet-drop tests**

Run:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop -- quiet_drop_
```

Expected: PASS (6 tests: mailbox prompt, skill quiet drop, steered row plus later prompt, loud skill event, submit while the worker is paused, second Cancel).

Then:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop -- cancel_drop_queue_true_cancels_running_and_queued
```

Expected: PASS. Loud `drop_queue: true` still cancels running and queued rows.

- [ ] **Step 7: Commit**

```bash
git add crates/shell/src/session/commands.rs crates/shell/src/session/mod.rs crates/shell/src/lib.rs crates/shell/src/session/actor.rs crates/shell/tests/turn_loop.rs crates/shell/tests/cancel.rs crates/shell/tests/extension_ops.rs crates/shell/tests/extensions_e2e.rs crates/shell/tests/mcp_lifecycle.rs crates/shell/tests/agents_md_discovery.rs crates/shell/tests/session_tui_events.rs crates/shell/tests/subscribe.rs crates/nanobuild/src/headless.rs crates/nanobuild/src/session_ui/session_ops.rs crates/nanobuild/src/session_ui/runtime.rs crates/nanobuild/src/session_ui_tests.rs
git commit -m "feat(shell): return the queue rows a quiet cancel drops"
```

---

### Task 2: Pure splice plan

**Files:**
- Create: `crates/nanobuild/src/session_ui/restore.rs`
- Modify: `crates/nanobuild/src/session_ui/mod.rs` (`mod restore;`)

**Interfaces:**
- Consumes: `shell::RestoredQueueItem`
- Produces:
  - `RestoreCapture { s0: String, editing_prompt_id: Option<String>, edit_stash: Option<String> }`
  - `RestoreApply::{ Keep, Replace(String) }` — empty `Replace` means `clear_input`
  - `pub(crate) fn plan_restore(current: &str, capture: &RestoreCapture, rows: &[RestoredQueueItem]) -> RestoreApply`
  - `pub(crate) fn apply_planned_restore(view: &mut dyn SessionView, apply: RestoreApply)`

- [ ] **Step 1: Write the failing unit tests**

Create `restore.rs` with `plan_restore` returning `RestoreApply::Keep` for every input, then these tests:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use shell::RestoredQueueItem;

    fn row(id: &str, text: &str) -> RestoredQueueItem {
        RestoredQueueItem {
            prompt_id: id.into(),
            text: text.into(),
        }
    }

    fn cap(s0: &str, editing: Option<&str>, stash: Option<&str>) -> RestoreCapture {
        RestoreCapture {
            s0: s0.into(),
            editing_prompt_id: editing.map(str::to_string),
            edit_stash: stash.map(str::to_string),
        }
    }

    #[test]
    fn plan_restore_joins_queue_then_draft() {
        let apply = plan_restore(
            "等等",
            &cap("等等", None, None),
            &[row("A", "继续"), row("S", "/skill review")],
        );
        assert_eq!(apply, RestoreApply::Replace("继续\n/skill review\n等等".into()));
    }

    #[test]
    fn plan_restore_keeps_full_text_and_internal_newlines() {
        let body = format!("{}\nsecond", "x".repeat(90));
        let apply = plan_restore("", &cap("", None, None), &[row("A", &body)]);
        assert_eq!(apply, RestoreApply::Replace(body));
    }

    #[test]
    fn plan_restore_keeps_unsaved_edit_then_stash() {
        let apply = plan_restore(
            "A2",
            &cap("A2", Some("A"), Some("等等")),
            &[row("A", "saved-a"), row("B", "d")],
        );
        assert_eq!(apply, RestoreApply::Replace("A2\nd\n等等".into()));
    }

    #[test]
    fn plan_restore_blank_s0_uses_returned_edit_text() {
        let apply = plan_restore(
            "   ",
            &cap("   ", Some("A"), Some("D")),
            &[row("A", "saved-a")],
        );
        assert_eq!(apply, RestoreApply::Replace("saved-a\nD".into()));
    }

    #[test]
    fn plan_restore_steered_edit_swaps_stash_and_drops_s0() {
        let apply = plan_restore(
            "A2",
            &cap("A2", Some("A"), Some("D")),
            &[row("B", "b")],
        );
        assert_eq!(apply, RestoreApply::Replace("b\nD".into()));
    }

    #[test]
    fn plan_restore_steered_edit_without_stash_clears_when_no_other_rows() {
        let apply = plan_restore("A2", &cap("A2", Some("A"), None), &[]);
        assert_eq!(apply, RestoreApply::Replace(String::new()));
    }

    #[test]
    fn plan_restore_empty_batch_keeps_existing_draft() {
        let apply = plan_restore("D", &cap("D", None, None), &[]);
        assert_eq!(apply, RestoreApply::Keep);
    }

    #[test]
    fn plan_restore_typing_keeps_current_text_other_rows_and_stash() {
        let apply = plan_restore(
            "A3",
            &cap("A2", Some("A"), Some("D")),
            &[row("A", "saved-a"), row("B", "B"), row("B", "duplicate")],
        );
        assert_eq!(apply, RestoreApply::Replace("A3\nB\nD".into()));
    }

    #[test]
    fn plan_restore_typing_without_edit_appends_rows_only() {
        let apply = plan_restore(
            "NEW",
            &cap("D", None, None),
            &[row("A", "a"), row("B", "b"), row("B", "again")],
        );
        assert_eq!(apply, RestoreApply::Replace("NEW\na\nb".into()));
    }

    #[test]
    fn plan_restore_typing_with_nothing_else_keeps_new_text() {
        let apply = plan_restore("NEW", &cap("D", None, None), &[]);
        assert_eq!(apply, RestoreApply::Keep);
    }

    #[test]
    fn plan_restore_skips_blank_segments() {
        let apply = plan_restore(
            "D",
            &cap("D", None, None),
            &[row("A", "  \n"), row("B", "b")],
        );
        assert_eq!(apply, RestoreApply::Replace("b\nD".into()));
    }
}
```

- [ ] **Step 2: Run the unit tests and confirm they fail**

Run:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- session_ui::restore::tests
```

Expected: FAIL. `plan_restore_joins_queue_then_draft` expects `Replace(...)` and gets `Keep`.

- [ ] **Step 3: Implement `plan_restore`**

```rust
use shell::RestoredQueueItem;

use crate::ui::SessionView;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RestoreCapture {
    pub s0: String,
    pub editing_prompt_id: Option<String>,
    pub edit_stash: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RestoreApply {
    Keep,
    Replace(String),
}

pub(crate) fn apply_planned_restore(view: &mut dyn SessionView, apply: RestoreApply) {
    match apply {
        RestoreApply::Keep => {}
        RestoreApply::Replace(text) if text.is_empty() => view.clear_input(),
        RestoreApply::Replace(text) => view.set_input(&text),
    }
}

fn trimmed_segment(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn push_segment(out: &mut Vec<String>, text: &str) {
    if let Some(segment) = trimmed_segment(text) {
        out.push(segment);
    }
}

fn joined(segments: Vec<String>) -> String {
    segments.join("\n")
}

pub(crate) fn plan_restore(
    current: &str,
    capture: &RestoreCapture,
    rows: &[RestoredQueueItem],
) -> RestoreApply {
    let editing = capture.editing_prompt_id.as_deref();
    if current != capture.s0 {
        let mut seen = std::collections::HashSet::new();
        let mut extra = Vec::new();
        for row in rows {
            if !seen.insert(row.prompt_id.clone()) {
                continue;
            }
            if editing == Some(row.prompt_id.as_str()) {
                continue;
            }
            push_segment(&mut extra, &row.text);
        }
        if let Some(stash) = capture.edit_stash.as_deref() {
            push_segment(&mut extra, stash);
        }
        if extra.is_empty() {
            return RestoreApply::Keep;
        }
        let tail = joined(extra);
        if current.is_empty() {
            return RestoreApply::Replace(tail);
        }
        return RestoreApply::Replace(format!("{current}\n{tail}"));
    }

    let mut seen = std::collections::HashSet::new();
    let mut saw_edit = false;
    let mut segments = Vec::new();
    for row in rows {
        if !seen.insert(row.prompt_id.clone()) {
            continue;
        }
        if editing == Some(row.prompt_id.as_str()) {
            saw_edit = true;
            if capture.s0.trim().is_empty() {
                push_segment(&mut segments, &row.text);
            } else {
                push_segment(&mut segments, &capture.s0);
            }
        } else {
            push_segment(&mut segments, &row.text);
        }
    }

    if editing.is_some() {
        if saw_edit {
            if let Some(stash) = &capture.edit_stash {
                push_segment(&mut segments, stash);
            }
        } else if let Some(stash) = &capture.edit_stash {
            push_segment(&mut segments, stash);
        }
        return RestoreApply::Replace(joined(segments));
    }

    if seen.is_empty() {
        return RestoreApply::Keep;
    }
    push_segment(&mut segments, &capture.s0);
    RestoreApply::Replace(joined(segments))
}
```

`HashSet::insert` of `prompt_id` makes each id appear once, first wins. `current == s0` is exact, not trimmed. A steered edit (id absent from `rows`) does not push `S0`; it pushes the stash or replaces with whatever other rows remain, and an empty join clears. An empty batch with no edit returns `Keep`. When `current != s0`, keep `current`, skip the editing row, append the other rows, then append `edit_stash` once. Do not drop the stash on that path.

- [ ] **Step 4: Re-run the unit tests**

Run:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- session_ui::restore::tests
```

Expected: PASS (11 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/session_ui/restore.rs crates/nanobuild/src/session_ui/mod.rs
git commit -m "feat(tui): plan how a dropped queue splices into the composer"
```

---

### Task 3: Ctrl+C waits for that batch, then splices

**Files:**
- Modify: `crates/nanobuild/src/ui/input_event.rs`
- Modify: `crates/nanobuild/src/ui/session_view.rs`
- Modify: `crates/nanobuild/src/ui/snapshots.rs`
- Modify: `crates/nanobuild/src/session_ui/runtime.rs`
- Modify: `crates/nanobuild/src/session_ui/session_ops.rs`
- Modify: `crates/nanobuild/src/session_ui/input.rs`
- Modify: `crates/nanobuild/src/session_ui/event_loop.rs`
- Modify: `crates/nanobuild/src/session_ui/commands.rs`
- Modify: `crates/nanobuild/src/session_ui/overlay_build.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs` (`NullView`, only if it does not inherit the default)
- Modify: `crates/nanobuild/src/session_ui_tests.rs`
- Modify: every `InputEvent::CtrlC` literal (list below)
- Modify: every `PromptQueueView { running_prompt_id, queued }` literal so it sets `unconfirmed: Vec::new()`

**Interfaces:**
- Consumes: `plan_restore`, `apply_planned_restore`, `RestoreCapture`, `RestoredQueueItem`, `SessionCommand::Cancel { quiet_drop }`
- Produces:
  - `InputEvent::CtrlC { queue_edit_aborted: bool, editing_prompt_id: Option<String>, edit_stash: Option<String> }`
  - `SessionView::input_text(&self) -> String` with default `String::new()`
  - `PromptQueueView::note_unconfirmed(&mut self, prompt_id: String)`, `clear_unconfirmed(&mut self)`, `has_unconfirmed(&self) -> bool`
  - `CancelWait { rx: oneshot::Receiver<Vec<RestoredQueueItem>>, restore: Option<RestoreCapture>, exit_ack: bool }` stored as `SessionRuntime.cancel_wait`

- [ ] **Step 1: Write the failing session-ui tests**

In `session_ui_tests.rs`, replace `ctrl_c_keep_queue_idle_clears_draft`, `ctrl_c_keep_queue_idle_edit_sends_abort_false`, and `ctrl_c_keep_queue_running_edit_sends_only_cancel_false` with the tests below. Keep `ctrl_c_keep_queue_second_before_ack_exits` and `ctrl_c_keep_queue_rewind_intercept_aborts_edit`, updated for the new event fields and stash behavior.

`RecordingView` must implement `input_text` by cloning the mutex (treat `None` as `""`). `TuiView` must implement `input_text` as `self.input.buffer().to_string()`.

Helper used by the tests and by the event loop, `pub(crate)` next to the Ctrl+C handler:

```rust
pub(crate) fn apply_restore_rows(
    view: &mut dyn SessionView,
    capture: Option<RestoreCapture>,
    rows: &[shell::RestoredQueueItem],
) {
    if let Some(capture) = capture {
        apply_planned_restore(view, plan_restore(&view.input_text(), &capture, rows));
    }
}
```

Tests take `cancel_wait`, pull `restore` off it, and pass the rows in. They do not need a live actor. Dropping the wait, or leaving it with `restore: None`, are both fine on the exit-ack path: a late vec must not call `set_input`.

```rust
fn apply_restore_rows_from_wait(
    wait: &mut Option<CancelWait>,
    view: &mut dyn SessionView,
    rows: Vec<shell::RestoredQueueItem>,
) {
    let capture = wait.take().and_then(|pending| pending.restore);
    apply_restore_rows(view, capture, &rows);
}
```

The existing `if self.cancel_ack.is_some() { return Some(1); }` in `input.rs` runs before `handle_ctrl_c`. Replace it. An idle in-flight wait shares `cancel_wait` and has `exit_ack: false`; that press returns `None` and does not send another `Cancel`. Only `exit_ack: true` returns `Some(1)` and clears `restore`.

```rust
fn ctrl_c(editing: bool, id: Option<&str>, stash: Option<&str>) -> InputEvent {
    InputEvent::CtrlC {
        queue_edit_aborted: editing,
        editing_prompt_id: id.map(str::to_string),
        edit_stash: stash.map(str::to_string),
    }
}

#[tokio::test]
async fn ctrl_c_restores_queue_text_without_submit() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "a"), wait_item("B", "b")];
    let mut view = RecordingView::new();
    view.set_input("D");
    let code = rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    assert!(code.is_none());
    assert_eq!(view.input_text(), "D");
    let respond_to = match cmd_rx.try_recv() {
        Ok(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: true,
            respond_to,
        }) => respond_to,
        other => panic!("expected quiet cancel, got {other:?}"),
    };
    assert!(cmd_rx.try_recv().is_err());
    assert!(rt.cancel_wait.as_ref().is_some_and(|wait| wait.exit_ack));
    assert!(view.cancelling.load(Ordering::SeqCst) > 0);
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![
            shell::RestoredQueueItem { prompt_id: "A".into(), text: "a".into() },
            shell::RestoredQueueItem { prompt_id: "B".into(), text: "b".into() },
        ],
    );
    assert_eq!(view.input_text(), "a\nb\nD");
    let _ = respond_to;
}

#[tokio::test]
async fn ctrl_c_restore_keeps_unsaved_edit_then_stash() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "saved-a"), wait_item("B", "b")];
    let mut view = RecordingView::new();
    view.set_input("A2");
    rt.dispatch_input(ctrl_c(true, Some("A"), Some("D")), &mut view)
        .await;
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: true,
            ..
        })
    ));
    assert!(cmd_rx.try_recv().is_err(), "must not also Abort");
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![
            shell::RestoredQueueItem { prompt_id: "A".into(), text: "saved-a".into() },
            shell::RestoredQueueItem { prompt_id: "B".into(), text: "b".into() },
        ],
    );
    assert_eq!(view.input_text(), "A2\nb\nD");
}

#[tokio::test]
async fn idle_ctrl_c_restores_queue_without_ack() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.queued = vec![wait_item("A", "a")];
    let mut view = RecordingView::new();
    view.set_input("D");
    let cancelling = view.cancelling.clone();
    assert!(rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await
        .is_none());
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: true,
            ..
        })
    ));
    assert!(rt.cancel_wait.as_ref().is_some_and(|wait| !wait.exit_ack));
    assert_eq!(cancelling.load(Ordering::SeqCst), 0);
    assert_eq!(view.input_text(), "D");
    assert!(rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await
        .is_none());
    assert!(cmd_rx.try_recv().is_err(), "second idle Ctrl+C must not Cancel again");
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![shell::RestoredQueueItem { prompt_id: "A".into(), text: "a".into() }],
    );
    assert_eq!(view.input_text(), "a\nD");
    rt.queue.queued.clear();
    rt.queue.clear_unconfirmed();
    assert!(rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await
        .is_none());
    assert_eq!(view.input_text(), "");
    assert!(cmd_rx.try_recv().is_err());
}

#[tokio::test]
async fn manual_compact_ctrl_c_drops_without_restore() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    let (_tx, rx) = oneshot::channel();
    rt.compact_rx = Some(rx);
    rt.queue.queued = vec![wait_item("A", "a")];
    let mut view = RecordingView::new();
    view.set_input("D");
    rt.dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    assert_eq!(view.input_text(), "D");
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: false,
            ..
        })
    ));
    assert!(rt.cancel_wait.as_ref().is_some_and(|wait| wait.restore.is_none() && wait.exit_ack));
}

#[tokio::test]
async fn manual_compact_ctrl_c_editing_restores_stash_then_drops() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    let (_tx, rx) = oneshot::channel();
    rt.compact_rx = Some(rx);
    rt.queue.queued = vec![wait_item("A", "saved-a"), wait_item("B", "b")];
    let mut view = RecordingView::new();
    view.set_input("A2");
    rt.dispatch_input(ctrl_c(true, Some("A"), Some("D")), &mut view)
        .await;
    assert_eq!(view.input_text(), "D");
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: false,
            ..
        })
    ));
    assert!(cmd_rx.try_recv().is_err());
    assert!(rt.cancel_wait.as_ref().is_some_and(|wait| wait.restore.is_none()));
}

#[tokio::test]
async fn ctrl_c_restore_includes_row_not_yet_in_ui() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.note_unconfirmed("A".into());
    let mut view = RecordingView::new();
    view.set_input("D");
    rt.dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: true,
            ..
        })
    ));
    assert!(!rt.queue.has_unconfirmed());
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![shell::RestoredQueueItem { prompt_id: "A".into(), text: "hidden-full".into() }],
    );
    assert_eq!(view.input_text(), "hidden-full\nD");
}

#[tokio::test]
async fn ctrl_c_restore_omits_row_steered_before_drop() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "a"), wait_item("B", "b")];
    let mut view = RecordingView::new();
    view.set_input("D");
    rt.dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![shell::RestoredQueueItem { prompt_id: "A".into(), text: "a".into() }],
    );
    assert_eq!(view.input_text(), "a\nD");
    assert!(!view.input_text().contains('b'));
}

#[tokio::test]
async fn ctrl_c_restore_typing_while_waiting_does_not_overwrite() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "saved-a"), wait_item("B", "B")];
    let mut view = RecordingView::new();
    view.set_input("A2");
    rt.dispatch_input(ctrl_c(true, Some("A"), Some("D")), &mut view)
        .await;
    view.set_input("A3");
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![
            shell::RestoredQueueItem { prompt_id: "A".into(), text: "saved-a".into() },
            shell::RestoredQueueItem { prompt_id: "B".into(), text: "B".into() },
        ],
    );
    assert_eq!(view.input_text(), "A3\nB\nD");
}

#[tokio::test]
async fn ctrl_c_restore_turn_ended_before_ack_splices_once() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let inject = event_tx.clone();
    let release_restore = Arc::new(Notify::new());
    let release_for_actor = release_restore.clone();
    tokio::spawn(async move {
        let mut delayed_restore = false;
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Cancel { respond_to, .. } if !delayed_restore => {
                    delayed_restore = true;
                    let _ = event_tx.send(SessionEvent::TurnEnded {
                        prompt_id: "C".into(),
                        outcome: TurnOutcome::Cancelled,
                    });
                    let release = release_for_actor.clone();
                    tokio::spawn(async move {
                        release.notified().await;
                        let _ = respond_to.send(vec![
                            shell::RestoredQueueItem { prompt_id: "A".into(), text: "a".into() },
                            shell::RestoredQueueItem { prompt_id: "B".into(), text: "b".into() },
                        ]);
                    });
                }
                SessionCommand::Cancel { respond_to, .. } => {
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::Shutdown => break,
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                other => drop(other),
            }
        }
    });
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "restore".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/restore.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let mut view = RecordingView::new();
    view.set_input("D");
    let input_text = view.input_text.clone();
    let input_sets = view.input_sets.clone();
    input_sets.store(0, Ordering::SeqCst);
    let turn_ended = view.turn_ended.clone();
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            AgentDefinition::builtin(),
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });

    inject
        .send(SessionEvent::PromptQueueState {
            running_prompt_id: Some("C".into()),
            running_key: None,
            queued: vec![wait_item("A", "a"), wait_item("B", "b")],
        })
        .unwrap();
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while turn_ended.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("TurnEnded must be applied before the restore oneshot");
    sleep(Duration::from_millis(50)).await;
    assert_eq!(input_text.lock().unwrap().as_deref(), Some("D"));
    assert_eq!(input_sets.load(Ordering::SeqCst), 0, "TurnEnded must not splice");

    release_restore.notify_one();
    timeout(Duration::from_secs(2), async {
        while input_sets.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the restore oneshot must splice");
    assert_eq!(input_text.lock().unwrap().as_deref(), Some("a\nb\nD"));
    sleep(Duration::from_millis(50)).await;
    assert_eq!(input_sets.load(Ordering::SeqCst), 1, "the batch is applied once");

    inject
        .send(SessionEvent::PromptQueueState {
            running_prompt_id: None,
            running_key: None,
            queued: Vec::new(),
        })
        .unwrap();
    drop(input_tx);
    let code = timeout(Duration::from_secs(2), ui).await.unwrap().unwrap();
    assert_eq!(code, 0);
}
```

`RecordingView` gains `input_sets: Arc<AtomicUsize>`, incremented only in `set_input`. Clone it out before the view moves into the task, the same way `turn_ended_during_creating_keeps_ui_operation` clones `turn_ended`. `apply_restore_rows_from_wait` still locks the join for the other tests. It does not prove this ordering: `TurnEnded` is sent and applied while the oneshot is still held, then one `set_input` happens when the oneshot is released. `notify_one` keeps the permit if the restore task is not waiting yet. If the splice is lost because `TurnEnded` dropped the receiver, `input_sets` stays 0 and the wait times out. If both the `TurnEnded` arm and the ack arm splice, `input_sets` is 2. The fake answers only the first `Cancel` with that delayed batch; a later `Cancel` from shutdown sends `Vec::new()` immediately so `drop(input_tx)` can finish.

#[tokio::test]
async fn queue_send_now_still_starts_selected() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "a"), wait_item("B", "b")];
    let mut view = RecordingView::new();
    view.set_input("D");
    rt.dispatch_input(InputEvent::QueueSendNow("A".into()), &mut view)
        .await;
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::QueueSendNow { .. })
    ));
    assert!(cmd_rx.try_recv().is_err());
    assert_eq!(view.input_text(), "D");
    assert!(rt.cancel_wait.is_none());
}

#[tokio::test]
async fn second_ctrl_c_before_ack_exits() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "a")];
    let mut view = RecordingView::new();
    view.set_input("D");
    rt.dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    let code = rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    assert_eq!(code, Some(1));
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![shell::RestoredQueueItem { prompt_id: "A".into(), text: "a".into() }],
    );
    assert_eq!(view.input_text(), "D");
}
```

Update `ctrl_c_keep_queue_rewind_intercept_aborts_edit`: start from input `"A2"`, event `ctrl_c(true, Some("A"), Some("D"))`, expect composer `"D"`, `QueueAbortEdit { drain: false }`, and no `Cancel`.

Update every other `InputEvent::CtrlC { queue_edit_aborted }` / `InputEvent::CtrlC { queue_edit_aborted: false }` in `session_ui_tests.rs` and `tui/app.rs` to pass `editing_prompt_id: None, edit_stash: None` unless the test is one of the edit cases above. `matches!(..., InputEvent::CtrlC { .. })` can stay.

Add `unconfirmed: Vec::new()` to every `PromptQueueView { ... }` literal in `crates/nanobuild/src/tui/app.rs` and `crates/nanobuild/src/session_ui/mod.rs`.

`ctrl_c_keep_queue_second_before_ack_exits` currently assigns `rt.cancel_ack = Some(rx)`. Point that assignment at `cancel_wait` with `exit_ack: true` and `restore: None`, and keep a live sender so the receiver is not closed. Expect `Some(1)`.

- [ ] **Step 2: Run the new session-ui tests and confirm they fail**

Run:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- ctrl_c_restores_queue_text_without_submit
```

Expected: FAIL compiling (`ctrl_c` helper or `cancel_wait` missing) or FAIL the quiet-cancel assertion (`drop_queue: false` / no cancel on the idle path).

- [ ] **Step 3: Record the edit on Ctrl+C without restoring the stash**

`InputEvent::CtrlC` gains `editing_prompt_id: Option<String>` and `edit_stash: Option<String>`. `queue_edit_aborted` stays.

In `TuiView::handle_crossterm` for Ctrl+C, take `editing_queue` instead of calling `restore_queue_edit_stash`:

```rust
            Event::Key(key) if ctrl_char(&key, 'c') => {
                let editing = self.editing_queue.take();
                let editing_prompt_id = editing.as_ref().map(|session| session.prompt_id.clone());
                let edit_stash = editing.and_then(|session| session.stash);
                let queue_edit_aborted = editing_prompt_id.is_some();
                self.cancel_esc_arm();
                self.close_modal();
                self.overlays.copy = None;
                self.overlays.status = None;
                self.overlays.model = None;
                self.overlays.rename = None;
                self.overlays.unfocus_queue();
                Some(InputEvent::CtrlC {
                    queue_edit_aborted,
                    editing_prompt_id,
                    edit_stash,
                })
            }
```

Do not `set_input` or `clear_input` in this arm. Leave `queue_prev_len` alone.

Update `ctrl_c_keeps_queue_list_after_edit_restores_stash`: after Ctrl+C the buffer is still `"half-edited"`, `editing_queue` is `None`, the event's `edit_stash` is `Some("old draft")`, and `queue_edit_aborted` is true. The list stays unfocused and `queue_prev_len` stays 2.

Update `ctrl_c_keeps_queue_list_after_edit_with_empty_stash`: buffer stays `"half-edited"`, `edit_stash` is `None`, `queue_edit_aborted` is true.

`PromptQueueView`:

```rust
    pub unconfirmed: Vec<String>,

    pub fn note_unconfirmed(&mut self, prompt_id: String) {
        if self.running_prompt_id.as_deref() == Some(prompt_id.as_str()) {
            return;
        }
        if self.queued.iter().any(|row| row.prompt_id == prompt_id) {
            return;
        }
        if self.unconfirmed.iter().any(|id| id == &prompt_id) {
            return;
        }
        self.unconfirmed.push(prompt_id);
    }

    pub fn clear_unconfirmed(&mut self) {
        self.unconfirmed.clear();
    }

    pub fn has_unconfirmed(&self) -> bool {
        !self.unconfirmed.is_empty()
    }
```

At the end of `apply`, after replacing `queued`:

```rust
            self.unconfirmed.retain(|id| {
                self.running_prompt_id.as_deref() != Some(id.as_str())
                    && !self.queued.iter().any(|row| row.prompt_id == *id)
            });
```

`Default` already fills the new field when the struct is `PromptQueueView::default()`. Literals must name it.

After `mark_submitted` in `handle_line_with_route` and in the event-loop first-prompt path, call `note_unconfirmed` with that prompt id (a busy follow-up is recorded; an idle submit that `mark_submitted` already stored as `running_prompt_id` is skipped). In `submit_skill_turn`, call `queue.note_unconfirmed(prompt_id)` after `mark_submitted`. In `apply_prompt_lifecycle`, on `PromptStarted` or `PromptSteered`, `retain` that id out of `unconfirmed` the same way `apply` does.

- [ ] **Step 4: Branch Ctrl+C in session_ui**

Replace `SessionRuntime.cancel_ack` with:

```rust
pub(crate) struct CancelWait {
    pub rx: oneshot::Receiver<Vec<shell::RestoredQueueItem>>,
    pub restore: Option<RestoreCapture>,
    pub exit_ack: bool,
}

pub cancel_wait: Option<CancelWait>,
```

`request_cancel`, `handle_ctrl_c`, `wait_cancel_ack`, `install_prepared_session`, and the event-loop select all use `cancel_wait`. `request_cancel` and `wait_cancel_ack` / headless-equivalent loud cancels set `restore: None` and `exit_ack: true` (request_cancel) or just await the vec (`wait_cancel_ack`). `handle_ctrl_c` grows `quiet_drop: bool` and `restore: Option<RestoreCapture>`. It still returns `Some(1)` only when `cancel_wait` is already `Some` **and** `exit_ack` is true. When `exit_ack` is false, `handle_ctrl_c` returns `None` without sending. When it sends, it stores one `CancelWait`. Loud compact passes `restore: None`. Quiet passes the capture.

`input.rs` Ctrl+C arm, after the existing rewind / delete / replace / "rewind cannot be stopped" / Creating intercepts:

On each of those intercepts, if `queue_edit_aborted`, `set_input` the stash or `clear_input` when `edit_stash` is `None`, then `queue_abort_edit(false)` as today. Do not Cancel and do not splice. Read `s0` with `view.input_text()` at the start of the arm, before those intercepts mutate the composer.

Then:

1. `cancel_wait` with `exit_ack`: set `restore` to `None` on that wait (the in-flight vec must not splice) and return `Some(1)`.
2. `cancel_wait` with `!exit_ack`: return `None`.
3. `compact_rx.is_some()`: if `queue_edit_aborted`, restore stash or clear immediately. Send `Cancel { drop_queue: true, quiet_drop: false }` with `restore: None` and `exit_ack: true`. `set_cancelling` as today. Do not `set_input` from a later vec (`restore` is `None`).
4. Otherwise if `ctrl_c_work_outstanding(...)` or `!queue.queued.is_empty()` or `queue.has_unconfirmed()`: `queue.clear_unconfirmed()`. Build `RestoreCapture { s0, editing_prompt_id, edit_stash }`. Send `Cancel { drop_queue: true, quiet_drop: true }`. `exit_ack` is true only when `ctrl_c_work_outstanding` was true. `set_cancelling` only in that same outstanding case (ask, running, compact already handled, or extension). Do not `set_input` in this step.
5. Otherwise: if `queue_edit_aborted`, restore stash or clear, and `queue_abort_edit(false)`. If not editing and the composer is non-empty, `clear_input`. No Cancel.

Stash restore helper, used by compact, intercepts, and step 5:

```rust
fn restore_edit_stash(view: &mut dyn SessionView, stash: &Option<String>) {
    match stash {
        Some(text) => view.set_input(text),
        None => view.clear_input(),
    }
}
```

Event loop: the select arm awaits `cancel_wait.rx`, takes the wait, then calls `apply_restore_rows(view, pending.restore, &rows)`. If `exit_ack` was true, then run today's `maybe_enter_creating_from_cancel` and `apply_after_cancel`. If `exit_ack` was false, do not enter session replace and do not `set_cancelling`.

On `SessionEvent::TurnEnded`: if `cancel_wait.restore` is `Some`, `try_recv` the oneshot. `Ok(rows)` delivers the splice and clears the wait, then runs the exit-ack follow-up only when `exit_ack` was true. `Err(Empty)` leaves the wait in place so the ack arm still splices, and this arm must not splice. `Err(Closed)` clears the wait without `set_input`. If `restore` is `None`, keep today's behavior and drop the wait on `TurnEnded`. The actor sends `TurnEnded` before the oneshot; `biased` select can observe the event first. `ctrl_c_restore_turn_ended_before_ack_splices_once` is the test for that order. Do not drop the receiver there.

`install_prepared_session` sets `cancel_wait = None` where it used to clear `cancel_ack`.

- [ ] **Step 5: Run the Ctrl+C tests**

Run:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- ctrl_c_
```

Expected: PASS. This prefix covers `ctrl_c_restores_queue_text_without_submit`, `ctrl_c_restore_keeps_unsaved_edit_then_stash`, `ctrl_c_restore_includes_row_not_yet_in_ui`, `ctrl_c_restore_omits_row_steered_before_drop`, `ctrl_c_restore_typing_while_waiting_does_not_overwrite`, `ctrl_c_keeps_queue_list_unfocused`, the two updated edit-key tests, and `ctrl_c_keep_queue_rewind_intercept_aborts_edit`.

Then:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- idle_ctrl_c_restores_queue_without_ack
```

Expected: PASS.

Then:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- manual_compact_ctrl_c_
```

Expected: PASS (both compact tests).

Then:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- queue_send_now_still_starts_selected
```

Expected: PASS.

Then:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- second_ctrl_c_before_ack_exits
```

Expected: PASS.

Then:

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- ctrl_c_restore_turn_ended_before_ack_splices_once
```

Expected: PASS. `TurnEnded` leaves the composer at `D`; the later oneshot sets it to `a\nb\nD` once.

- [ ] **Step 6: Commit**

```bash
git add crates/nanobuild/src/ui/input_event.rs crates/nanobuild/src/ui/session_view.rs crates/nanobuild/src/ui/snapshots.rs crates/nanobuild/src/session_ui/runtime.rs crates/nanobuild/src/session_ui/session_ops.rs crates/nanobuild/src/session_ui/input.rs crates/nanobuild/src/session_ui/event_loop.rs crates/nanobuild/src/session_ui/commands.rs crates/nanobuild/src/session_ui/overlay_build.rs crates/nanobuild/src/session_ui/restore.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/session_ui_tests.rs crates/nanobuild/src/headless.rs
git commit -m "feat(tui): splice a quiet-cancelled queue back into the composer"
```

Add `crates/nanobuild/src/session_ui/mod.rs` if `CancelWait` or `apply_restore_rows` is re-exported from there. Do not stage this plan.

---

## Spec coverage

| Spec | Task |
| --- | --- |
| §1 batch is the actor's drop, not the UI snapshot | Task 1 `quiet_drop_returns_mailbox_prompt_not_yet_observed`; Task 3 `ctrl_c_restore_includes_row_not_yet_in_ui` |
| §1 steered row omitted, sibling kept | Task 1 `quiet_drop_omits_steered_row_and_prompt_sent_after_cancel`; Task 3 `ctrl_c_restore_omits_row_steered_before_drop` |
| §1 / §3 edit uses `S0`, then stash | Task 2 `plan_restore_keeps_unsaved_edit_then_stash`; Task 3 `ctrl_c_restore_keeps_unsaved_edit_then_stash` |
| §1 steered edit does not splice `S0` | Task 2 `plan_restore_steered_edit_swaps_stash_and_drops_s0` |
| §1 Skill `original_input`, no cancelled card | Task 1 `quiet_drop_skill_omits_invocation_event` |
| §1 compact drops without splicing; editing restores stash first | Task 3 `manual_compact_ctrl_c_drops_without_restore`, `manual_compact_ctrl_c_editing_restores_stash_then_drops` |
| §1 idle Ctrl+C is not an exit ack; the next press after the splice clears | Task 3 `idle_ctrl_c_restores_queue_without_ack` |
| §3 empty batch does not `set_input` | Task 2 `plan_restore_empty_batch_keeps_existing_draft` |
| §3 / §4.1 typing keeps the new text, other rows, and the stash once | Task 2 `plan_restore_typing_keeps_current_text_other_rows_and_stash`; Task 3 `ctrl_c_restore_typing_while_waiting_does_not_overwrite` |
| §4 episode stays open until the acks; Enter during the wait is restored, not stranded | Task 1 `quiet_drop_submit_while_worker_still_running_restores_text`, `quiet_drop_second_cancel_clears_cutoff_with_the_episode` |
| §5 `TurnEnded` then the oneshot splices once | Task 3 `ctrl_c_restore_turn_ended_before_ack_splices_once` |
| §4.1 second Ctrl+C with an exit ack returns 1 and does not splice | Task 3 `second_ctrl_c_before_ack_exits` |
| §4.1 idle second Ctrl+C while waiting does not exit or send again | Task 3 `idle_ctrl_c_restores_queue_without_ack` |
| §4.1 prompt already sent but not in `PromptQueueState` | `PromptQueueView.unconfirmed` + Task 3 `ctrl_c_restore_includes_row_not_yet_in_ui` |
| §4.1 rewind / delete / Creating intercepts restore stash and `QueueAbortEdit { drain: false }` | Task 3 rewind test; same helper for the other intercepts |
| §5 Send now unchanged | Task 3 `queue_send_now_still_starts_selected` |
| §5 full text, not preview | Task 1 mailbox test (`alpha\nbeta-tail`) and Task 2 `plan_restore_keeps_full_text_and_internal_newlines` |
| Loud compact / exit still emit Skill cancelled | Task 1 `loud_drop_still_emits_skill_cancelled_and_empty_ack` |
| Permission `n` unchanged | no task |
