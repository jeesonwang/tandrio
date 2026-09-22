# Follow-up Queue and Steer Implementation Plan

> 2026-09-22 修订的空 Enter Send now、steer 前缀插入、列表 Ctrl+Enter noop、聚焦 footer 去掉 `Ctrl+Enter steer`，见 [2026-09-22-follow-up-send-routes.md](2026-09-22-follow-up-send-routes.md)。本文已落地的任务不要按旧的「空 Ctrl+Enter 提升队头 / 列表 Ctrl+Enter steer」再实现一遍。

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Mid-turn Enter queues without echoing a user bubble; `/steer` and Ctrl+Enter/Ctrl+O inject at the next turn-loop safe point without cancelling the running turn.

**Architecture:** One actor-owned FIFO with per-item `inject_target: Option<TurnKey>`. Lease marks rows in place; it never removes/requeues them, so rollback cannot append or reorder. `PromptQueueState` publishes the actor-issued `running_key`; every steer returns it as `expected_target`, and actor admission binds only on an exact still-open match, so a delayed A command can never attach to B. The worker leases copied payloads via `LeasePendingSteers`; actor retains queue rows and completion senders. Reminder+User persist through one atomic chat batch. A guard reports the persisted subset through idempotent `ResolveSteerLease`. Cancel, Send now, and `TurnFinished` close admission but defer their terminal transition until every active lease resolves, then downgrade unpersisted/late steer before the next turn starts. Injected users use `prompt_index: None` plus explicit `interjection: true`.

**Tech Stack:** Rust workspace (`shell`, `chat`, `nanobuild`); existing `turn_loop` scripted sampler; `toml_edit` + `write_config_atomic`.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-19-follow-up-queue-steer-design.md`
- Default `follow_up_behavior = "queue"`; illegal toml values → queue. No CLI/env flag.
- Do not wrap steer text in `<user_query>`. Reminder + raw User only.
- Do not combine consecutive follow-ups. Do not abort `drain_sample` / tools / compact.
- `SkillPrompt` is never submitted with `FollowUpRoute::SteerCurrent`.
- One cargo invocation, at most one TESTNAME: `cargo test -p <crate> --offline --lib <filter>` or `--test turn_loop <filter>`.
- Stage explicit paths. Commit format `<type>: <description>`. No co-author trailer.
- Queue pane Enter without Ctrl remains Send now even when steer mode is on.
- `Cancel { drop_queue: false }` and `queue_send_now` close the old target and become pending while it has active leases; after resolve they clear that target from **every remaining** queued row.
- Never encode successful steer as a dropped oneshot. Reply `TurnOutcome::Steered { target_prompt_id }`; `RecvError` means actor failure only.
- Never persist reminder and User with two independent `push_item` calls. Use the atomic chat batch API.
- Every lease is target-bound and cancel-aware. Its single idempotent resolve carries the persisted prompt ids; unpersisted rows never leave their deque positions.
- `expected_target` is a validation capability, not authority to choose a turn: mismatch/closed never rebinds to whatever is running now.
- Permission overlay: Ctrl+Enter / Ctrl+O are noops (do not confirm).
- Mid-turn skill must not `echo_skill_user` until `PromptStarted`.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/config.rs` | `FollowUpBehavior`, load/write `follow_up_behavior` |
| `crates/protocol/src/conversation.rs` | backward-compatible `UserItem.interjection` + constructor |
| `crates/chat/src/actor.rs`, `handle.rs` | atomic `push_items_batch` contract |
| `crates/shell/src/session/events.rs` | `PromptQueueState.running_key`, `QueuedPromptView.inject/leased`, `PromptStarted` / `PromptSteered` |
| `crates/shell/src/session/commands.rs` | `FollowUpRoute`, `TurnKey`, lease/resolve commands and payloads |
| `crates/shell/src/session/actor.rs` | target-bound in-place leases, pending transitions, finish close/downgrade, explicit `Steered` reply |
| `crates/nanobuild/src/headless.rs`, `tui/transcript.rs`, tests | exhaustively handle completion-only `TurnOutcome::Steered`; never render it as a `TurnEnded` outcome |
| `crates/shell/src/session/spawn.rs` | Put `cmd_tx` on `TurnCtx` |
| `crates/shell/src/session/mod.rs` | `TurnCtx.cmd_tx` |
| `crates/shell/src/session/steer.rs` | Reminder constants + cancel-safe lease guard + atomic inject |
| `crates/shell/src/session/turn.rs` | Target-bound safe-point calls, mention bind |
| `crates/shell/src/session/stationarity.rs` | `IdenticalToolCallRun::reset` |
| `crates/chat/src/compact.rs` | real-user anchor uses `interjection == false`; tail keeps steer User + inject reminder |
| `crates/nanobuild/src/session_ui/mod.rs`, `event_loop.rs`, `lib.rs` | initial config travels through `SessionUiOptions` |
| `crates/nanobuild/src/session_ui/*` | No mid-turn echo, `/steer`, dispatch SteerSubmit |
| `crates/nanobuild/src/tui/*` | Keys, footer, queue badge, Help |
| `README.md` / `README.zh-CN.md` | User-facing copy |

---

### Task 1: Persist `follow_up_behavior`

**Files:**
- Modify: `crates/nanobuild/src/config.rs`
- Modify: `crates/nanobuild/tests/cli_config.rs` (`empty_cfg`)
- Test: `#[cfg(test)]` in `config.rs`

**Interfaces:**
- Consumes: existing `write_config_atomic`, `FileConfig`
- Produces:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FollowUpBehavior {
    #[default]
    Queue,
    Steer,
}

impl FollowUpBehavior {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Steer => "steer",
        }
    }
    pub fn parse(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("steer") {
            Self::Steer
        } else {
            Self::Queue
        }
    }
}

pub fn write_follow_up_behavior(
    path: &Path,
    behavior: FollowUpBehavior,
) -> Result<(), ConfigWriteError>;
```

`AppConfig` gains `pub follow_up_behavior: FollowUpBehavior`. `FileConfig` gains `follow_up_behavior: Option<String>`. `load_config_with_dir` parses with `FollowUpBehavior::parse`; missing/garbage → `Queue`. Introduce/generalize `ConfigWriteError` instead of returning the skill-specific `SkillsDisabledError`. `write_follow_up_behavior` mirrors `write_skills_disabled`: `toml_edit` set top-level string, create file if missing, keep other keys, `0600` if `api_key` present.

- [ ] **Step 1: Write failing tests** in `config.rs`:

```rust
#[test]
fn follow_up_behavior_defaults_to_queue() {
    assert_eq!(FollowUpBehavior::parse(""), FollowUpBehavior::Queue);
    assert_eq!(FollowUpBehavior::parse("nope"), FollowUpBehavior::Queue);
    assert_eq!(FollowUpBehavior::parse("steer"), FollowUpBehavior::Steer);
}

#[test]
fn write_follow_up_behavior_roundtrip_preserves_other_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = \"grok-4\"\n").unwrap();
    write_follow_up_behavior(&path, FollowUpBehavior::Steer).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("model = \"grok-4\""));
    assert!(text.contains("follow_up_behavior = \"steer\""));
    write_follow_up_behavior(&path, FollowUpBehavior::Queue).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("follow_up_behavior = \"queue\""));
}
```

- [ ] **Step 2: Run** `cargo test -p nanobuild --offline --lib follow_up_behavior_defaults_to_queue`

Expected: FAIL (type missing).

- [ ] **Step 3: Implement** enum, `FileConfig` field, `AppConfig` field, parse in `load_config_with_dir`, `write_follow_up_behavior`. Update `empty_cfg()` in `cli_config.rs`.

- [ ] **Step 4: Run** `cargo test -p nanobuild --offline --lib follow_up_behavior` then `cargo test -p nanobuild --offline --test cli_config`

Expected: PASS.

- [ ] **Step 5: Commit** `feat(config): persist follow_up_behavior`

---

### Task 2: Target-bound admission, resolvable leases, and pending transitions

**Files:**
- Modify: `crates/shell/src/session/events.rs` (`QueuedPromptView`)
- Modify: `crates/shell/src/session/commands.rs`
- Modify: `crates/shell/src/session/actor.rs`
- Modify: `crates/shell/src/session/mod.rs` (`TurnCtx.cmd_tx`)
- Modify: `crates/shell/src/session/spawn.rs`
- Modify: every exhaustive `TurnOutcome` match, notably `crates/nanobuild/src/headless.rs`, `crates/nanobuild/src/tui/transcript.rs`, and test fixtures
- Modify: every `SessionCommand::Prompt {` / `QueuedPromptView {` literal
- Test: `crates/shell/tests/turn_loop.rs`
- Also: `TurnCtx {` literals in `host.rs` (via spawn), `tool_calls.rs` tests, `mcp_policy.rs`, `tool_lifecycle.rs`, `skills_history.rs` — give them a dummy `cmd_tx`

**Interfaces:**
- Consumes: Task 1 not required
- Produces:

```rust
// QueuedPromptView
pub struct TurnKey {
    pub prompt_id: String,
    pub generation: u64,
}

pub enum FollowUpRoute {
    Queue,
    SteerCurrent { expected_target: TurnKey },
}

// Add this variant to TurnOutcome. It is completion-reply only and must never
// appear in SessionEvent::TurnEnded.
pub enum TurnOutcome {
    // ...existing variants...
    Steered { target_prompt_id: String },
}

pub struct QueuedPromptView {
    pub prompt_id: String,
    pub preview: String,
    pub text: String,
    pub kind: QueuedKind,
    pub inject: bool,
    pub leased: bool,
}

pub struct SteerPayload {
    pub prompt_id: String,
    pub text: String,
}

pub struct SteerLease {
    pub lease_id: u64,
    pub target: TurnKey,
    pub items: Vec<SteerPayload>,
}

pub enum SteerResolveReason {
    Completed,
    Cancelled,
    PersistenceError,
    WorkerDropped,
}

// SessionCommand additions / changes
Prompt { prompt_id, text, route: FollowUpRoute, respond_to },
QueueSteer { prompt_id: String, expected_target: TurnKey },
LeasePendingSteers { target: TurnKey, respond_to: oneshot::Sender<Option<SteerLease>> },
ResolveSteerLease {
    lease_id: u64,
    persisted_prompt_ids: Vec<String>,
    reason: SteerResolveReason,
},
```

`QueuedPrompt` in actor gains `inject_target: Option<TurnKey>` and `lease_id: Option<u64>`. Actor owns the original `TurnRequest` and `respond_to` for the row's whole lifetime and leaves leased rows in their existing deque positions.

Allocate `TurnKey.generation` monotonically in the session actor whenever `start_turn` installs a new running request; never derive it from UI state or reset it when the same `prompt_id` is retried. `SteerPayload.text` is prompt text for a normal row and `original_input` for a skill row, so leasing never performs skill expansion.

`Prompt { route: SteerCurrent { expected_target } }`: actor stamps `inject_target` only when `running.key == expected_target` and admission is open. On missing/mismatched/closed target, enqueue as ordinary waiting, or start as an ordinary turn if idle. `QueueSteer` uses the same equality check but is a noop on mismatch. The UI key prevents retargeting; actor state remains the authority.

`lease_pending_steers(target)` walks the current deque order, marks matching unleased rows with one `lease_id`, and returns only copied `SteerPayload`s in that order. It does not remove rows or move their completion senders. Compact mailbox answers `None` without leasing.

Every queue mutation command (`QueueRemove`, `QueueTake`, `QueueSendNow`, duplicate `QueueSteer`) must reject a leased target row in the actor, even if a stale UI event reaches the mailbox before the updated view renders. While any lease is active, reject all `QueueReorder` commands so the copied payload order cannot diverge from the displayed deque order.

`ResolveSteerLease` removes only ids listed in `persisted_prompt_ids`, emits `PromptSteered`, and sends their `respond_to` `TurnOutcome::Steered { target_prompt_id }`. `Steered` is valid only on the submitted prompt's completion oneshot; `SessionEvent::TurnEnded` must reject/debug-assert it, and presentation/headless exhaustive matches must treat an observed value as an internal protocol error rather than a completed turn. Resolve clears the lease on every other row and applies the target's pending transition: cancel them for `drop_queue=true`, otherwise clear `inject_target` in place. Duplicate/late resolves are noops.

`SteerResolveReason` is diagnostic and supplies a safe fallback when no transition is pending: every non-persisted row clears `inject_target` in place. It must never override the persisted-id fact or downgrade a higher-priority pending transition.

`Cancel`, `QueueSendNow`, and `finish_turn(target)` first mark the `TurnKey` closed and publish `running_key=None` (the queue may remain busy while the transition is pending). If it has an active lease, store one `PendingTurnTransition`; Cancel/Send now signal worker cancellation, while finish waits for the guard's already-enqueued/drop resolve. Do not remove queue rows, reply oneshots, emit `TurnEnded`, or call `start_next_queued` until the lease resolves. The transition then clears the target from every late/unpersisted row and applies cancel, Send now, normal-finish, or terminal-error semantics. Idle `start_turn` never treats a stale target as an envelope.

Merge additional transitions monotonically with this priority: Shutdown/Delete > `Cancel { drop_queue: true }` > QueueSendNow > `Cancel { drop_queue: false }` > terminal Error > normal finish; keep the first command at equal priority. Test the merge function as a pure unit so mailbox/select ordering cannot change the result.

`clear_target(target)` is used after resolve by `queue_send_now` and `Cancel { drop_queue: false }`. `drop_queue: true` waits for resolve, preserves `Steered` for persisted rows, then sends `Cancelled` to every remaining row.

`TurnCtx` gains `pub cmd_tx: mpsc::UnboundedSender<SessionCommand>`. In `spawn`, create the channel **before** moving `turn_ctx` into the actor and assign `turn_ctx.cmd_tx = cmd_tx.clone()`.

- [ ] **Step 1: Write failing tests** in `turn_loop.rs` using existing `spawn_session` + `ScriptedResponse::Gated`:

```rust
#[tokio::test]
async fn queue_steer_binds_to_running_turn_without_starting() {
    // Gate A's first sample. Prompt B { route: Queue }.
    // QueueSteer { prompt_id: "B", expected_target: A.key }.
    // Drain events until PromptQueueState { running_key: Some(A.key), queued } has
    // queued[0].prompt_id == "B" && queued[0].inject.
    // assert!(matches!(b_rx.try_recv(), Err(TryRecvError::Empty)));
}

#[tokio::test]
async fn lease_pending_steers_marks_rows_and_preserves_arrival_order() {
    // Gate A. Enqueue W (inject false), S1 (true), W2 (false), S2 (true).
    // LeasePendingSteers(A) → ids [S1, S2].
    // Queue still contains [W,S1,W2,S2]; S1/S2 are leased and not editable.
}

#[tokio::test]
async fn send_now_clears_inject_on_remaining_rows() {
    // Gate A. Enqueue W and S; lease S; QueueSendNow { "W" } cancels A.
    // After TurnEnded A and PromptQueueState for W running:
    // S remains in its original deque slot with inject=false and is absent from W's first sample.
}

#[tokio::test]
async fn queue_steer_ignored_when_idle() {
    // No running turn. QueueSteer { prompt_id: "missing",
    // expected_target: stale_key } is a no-op (no panic, no queue).
}

#[tokio::test]
async fn late_steer_after_final_lease_downgrades_at_finish() {
    // Let A's final LeasePendingSteers return empty, then enqueue S before actor
    // handles TurnFinished(A). S must become an ordinary queued turn and must
    // never be injected into the next running turn.
}

#[tokio::test]
async fn stale_expected_target_never_rebinds_to_next_turn() {
    // Capture A.key, then let A finish and B start before actor handles S.
    // Prompt S with expected_target=A becomes ordinary waiting behind B;
    // QueueSteer with expected_target=A is noop. Neither appears in B's request.
}

#[tokio::test]
async fn closing_admission_publishes_no_running_key_while_still_busy() {
    // Hold an active lease, close A, and observe queue state before resolve.
    // running_key is None although busy remains true; a new Enter queues normally.
}

#[tokio::test]
async fn terminal_error_preserves_targeted_steer_as_waiting() {
    // A exits with sampler/provider/tool Error while S targets A. S survives
    // with inject=false and its completion sender stays live until S runs.
}

#[tokio::test]
async fn finish_waits_for_active_lease_resolution() {
    // Pause after chat batch commit but before ResolveSteerLease. Deliver
    // TurnFinished(A) first. A and S completion senders stay pending; after
    // resolve, S is Steered exactly once and only then may A end / B start.
}

#[tokio::test]
async fn actor_rejects_stale_mutation_of_leased_row() {
    // Lease S, then directly send remove/take/reorder/send-now/steer commands
    // without relying on UI disablement. S remains leased and unchanged.
}

#[test]
fn pending_transition_merge_is_monotonic() {
    // Exercise every priority pair in both arrival orders. A lower-priority
    // transition never replaces a higher-priority one; equal priority keeps first.
}
```

- [ ] **Step 2: Run** `cargo test -p shell --offline --test turn_loop queue_steer_binds_to_running_turn_without_starting`

Expected: FAIL (unknown field / command).

- [ ] **Step 3: Implement** structs, `PromptQueueState.running_key`, expected-target validation, in-place lease/resolve, pending transitions, finish close/downgrade, QueueSteer, and mailbox arms (main loop **and** compact inner loop). Fix every `Prompt {` literal with `route: Queue`; fix views with `inject/leased`; update every exhaustive `TurnOutcome` match and assert `TurnEnded` never carries `Steered`. Dummy `cmd_tx` in TurnCtx test fixtures.

- [ ] **Step 4: Run** separately: `queue_steer_binds_to_running_turn_without_starting`, `lease_pending_steers_marks_rows_and_preserves_arrival_order`, `actor_rejects_stale_mutation_of_leased_row`, `send_now_clears_inject_on_remaining_rows`, `late_steer_after_final_lease_downgrades_at_finish`, `stale_expected_target_never_rebinds_to_next_turn`, `closing_admission_publishes_no_running_key_while_still_busy`, `terminal_error_preserves_targeted_steer_as_waiting`, `finish_waits_for_active_lease_resolution`, `pending_transition_merge_is_monotonic`, then `cargo check -p nanobuild --offline`

Expected: PASS / clean.

- [ ] **Step 5: Commit** `feat(session): lease steer prompts to their target turn`

---

### Task 3: Atomic, cancel-safe injection at turn-loop safe points

**Files:**
- Create: `crates/shell/src/session/steer.rs`
- Modify: `crates/shell/src/session/mod.rs` (`mod steer`)
- Modify: `crates/shell/src/session/turn.rs`
- Modify: `crates/shell/src/session/stationarity.rs`
- Modify: `crates/chat/src/commands.rs` or actor command enum
- Modify: `crates/chat/src/actor.rs`
- Modify: `crates/chat/src/handle.rs`
- Modify: `crates/protocol/src/conversation.rs` (`UserItem.interjection`, constructor)
- Modify: every `UserItem {` literal (add `interjection: false` unless steer)
- Modify: `crates/shell/src/session/actor.rs` (resolve events, pending transitions, and explicit reply)
- Test: `crates/chat/src/handle.rs` or `crates/chat/tests/persist.rs`; `crates/shell/tests/turn_loop.rs`

**Interfaces:**
- Consumes: target-bound lease commands and `TurnCtx.cmd_tx` from Task 2
- Produces:

```rust
// steer.rs
pub const INTERJECTION_NOTE: &str = "The user sent a message while you were working:";
pub const UNFINISHED_TASKS_REMINDER: &str =
    "Make sure to complete any unfinished tasks from previous turns.";

pub fn interjection_reminder() -> String {
    format!("{INTERJECTION_NOTE}\n\n{UNFINISHED_TASKS_REMINDER}")
}

pub(crate) async fn inject_pending_steers(
    ctx: &TurnCtx,
    target: &TurnKey,
    cancel: &CancellationToken,
) -> Result<bool, TurnOutcome>
```

`inject_pending_steers`:
1. Request `LeasePendingSteers { target }`. Closed/mismatched target or empty lease returns `Ok(false)`.
2. Immediately create `SteerLeaseGuard`; it owns `persisted_prompt_ids`, and both its normal `resolve()` and `Drop` send the same idempotent `ResolveSteerLease`.
3. Before each batch, check `cancel`. `attach_mentions` builds the exact steer User payload and notices.
4. Call `chat.push_items_batch(vec![SystemReminder(...), User { prompt_index: None, interjection: true, ... }])`. The chat actor must make memory + JSONL all-or-nothing, using atomic rewrite/transaction semantics; two sequential `push_item` calls are forbidden. Once this request is sent, mask cooperative cancellation until its reply arrives; shutdown must leave the worker alive while an active lease owns an in-flight batch, rather than `abort()` it at the commit boundary.
5. After batch success, synchronously call `guard.mark_persisted(prompt_id)` **before** any `.await`, cancellation check, or fallible work. Continue with the remaining lease items. Skill rows do **not** emit `SkillInvocationUpdated`.
6. On cancel/panic/drop/persist error, the guard resolves the persisted subset and leaves current/unpersisted rows to the actor's pending-transition rules. Return `Err(TurnOutcome::Cancelled)` or `Err(persistence_outcome(...))` as appropriate.
7. After the loop, call `guard.resolve(reason)`; actor removes persisted rows, sends `TurnOutcome::Steered { target_prompt_id }`, emits `PromptSteered`, and restores/cancels the rest. Return `Ok(true)` iff at least one id persisted. Caller resets `identical_tool_calls`.

`push_items_batch` backend contract:
- `ChatPersistence::File`: build `next_items`, call the existing atomic temp-file rewrite/rename, then swap the in-memory vector and writer only after success.
- `ChatPersistence::Injected(AsyncWrite)`: return `ChatError::AtomicBatchUnsupported` before writing or mutating memory. A generic append-only writer cannot roll back a partial `write_all`; never emulate the batch with one or two appends.
- Existing single-item pushes keep their current behavior. Add direct chat tests for file success, rewrite failure, and injected-backend fail-before-write.

Call sites in `process_conversation_turn`:
- Loop top, **before** `run_len >= hard_stop_threshold` return.
- Before normal `Completed`, `Empty`, `StationarityEnded`, and `MaxTurnsReached` returns (do not increment `tool_turn_count` for the inject itself).
- Do **not** inject during `drain_sample`, `execute_tool_calls`, `compact_chat`, cancellation, persistence failure, or terminal sampler/provider/tool errors. Actor finish downgrade from Task 2 preserves those rows.
- The last empty lease is not a completion barrier; actor finish close handles the remaining race.

`IdenticalToolCallRun::reset(&mut self) { *self = Self::default(); }`

Idle start_turn of a previously inject-marked row that was **not** taken (e.g. QueueSteer then Send now cleared the flag) stays a normal prompt with no envelope.

- [ ] **Step 1: Write failing tests**

```rust
#[tokio::test]
async fn steer_injects_after_tool_batch_not_during_sample() {
    // Script: first sample returns one bash tool_call; second sample returns text "after-steer".
    // Gate the first sample. Prompt { id: "S",
    // route: SteerCurrent { expected_target: A.key }, text: "steer-me" }.
    // Probe the first ConversationRequest: no item content contains "steer-me".
    // Release. Second request items contain reminder prefix and a User "steer-me"
    // with prompt_index == None and interjection == true. No TurnEnded { prompt_id: "S" }.
    // s_rx.await is Steered { target_prompt_id: "A" }. A completes with "after-steer".
}

#[tokio::test]
async fn steer_before_completed_continues_turn() {
    // First sample text-only "draft", gated. Inject "steer-me". Release.
    // Must sample a second time (script second response "done").
    // Must not TurnEnded after the first sample.
}

#[tokio::test]
async fn stationarity_hard_stop_injects_first() {
    // Drive identical tool steps to IdenticalToolCallRun::hard_stop_threshold
    // with Prompt { route: SteerCurrent { expected_target: A.key },
    // text: "stop" } queued before the last tool return.
    // Outcome is not StationarityEnded until the model has seen User "stop".
}

#[tokio::test]
async fn inject_persist_failure_preserves_unwritten_in_place() {
    // Two inject rows. Commit S1, fail S2's atomic batch.
    // S1 reminder+User remain. Neither half of S2 is visible; S2 and later rows
    // remain queued with inject_target=None at their original deque positions.
}

#[tokio::test]
async fn atomic_batch_never_leaves_orphan_reminder() {
    // Inject a persistence failure between the logical reminder/User writes.
    // The batch API exposes neither item in memory or reloaded JSONL.
}

#[tokio::test]
async fn injected_writer_rejects_atomic_batch_before_writing() {
    // A recording AsyncWrite receives zero bytes; chat.items() is unchanged;
    // result is AtomicBatchUnsupported.
}

#[tokio::test]
async fn cancel_after_lease_before_batch_rolls_back_or_cancels() {
    // Pause after lease. Ctrl+C(drop_queue=true) must resolve S as Cancelled
    // and no injected item may appear in history.
}

#[tokio::test]
async fn send_now_after_lease_does_not_inject_old_turn() {
    // Pause after lease. QueueSendNow(W) rolls S back as ordinary waiting;
    // S is absent from old turn and W's first request.
}

#[tokio::test]
async fn cancel_after_batch_commit_before_resolve_keeps_steered_once() {
    // Pause after guard.mark_persisted(S), before ResolveSteerLease. Deliver
    // Ctrl+C or QueueSendNow first. Actor waits; resolve makes S Steered once,
    // and S never returns to the waiting queue or receives Cancelled.
}

#[tokio::test]
async fn skill_row_inject_does_not_emit_skill_failed() {
    // Enqueue SkillPrompt while A runs. QueueSteer that id with A.key. After inject, no
    // SkillInvocationUpdated { outcome: Failed | Cancelled } for that prompt_id.
}

#[test]
fn user_item_deserializes_legacy_and_new_jsonl_lines() {
    // Missing interjection defaults false; explicit true round-trips; false is
    // omitted during serialization for backward-compatible output.
}
```

- [ ] **Step 2: Run** `cargo test -p shell --offline --test turn_loop steer_injects_after_tool_batch_not_during_sample`

Expected: FAIL.

- [ ] **Step 3: Implement** the backward-compatible protocol marker/constructor and update every `UserItem` literal; then implement atomic chat batch, cancellation-masked batch acknowledgement, `steer.rs` persisted-subset guard, target-bound call sites, reset, explicit `Steered` reply, and mention bake-in for steer User content. Make shutdown defer worker abort while the target owns an active lease.

- [ ] **Step 4: Run** `cargo test -p protocol --offline --lib user_item_deserializes_legacy_and_new_jsonl_lines`, chat batch tests including `injected_writer_rejects_atomic_batch_before_writing`, then each new shell test separately, including `atomic_batch_never_leaves_orphan_reminder`, `cancel_after_lease_before_batch_rolls_back_or_cancels`, `send_now_after_lease_does_not_inject_old_turn`, and `cancel_after_batch_commit_before_resolve_keeps_steered_once`; finally run `second_prompt_queues_and_runs_after_first`.

Expected: PASS (queue path unchanged).

- [ ] **Step 5: Commit** `feat(shell): inject steered prompts at turn safe points`

---

### Task 4: Compact anchor, retained interjection tail, and mentions

**Files:**
- Modify: `crates/chat/src/compact.rs` (`last_user_index`, `is_keepable_tail_item`)
- Modify: `crates/shell/src/session/turn.rs` (`apply_current_user_attachments`)
- Test: `crates/chat/src/compact.rs` unit tests; `crates/shell/tests/turn_loop.rs` mention/compact if present

**Interfaces:**
- Consumes: backward-compatible marker and steer User with `prompt_index: None, interjection: true` from Task 3
- Produces:

```rust
pub fn last_user_index(items: &[ConversationItem]) -> Option<usize> {
    items.iter().rposition(|item| {
        matches!(item, ConversationItem::User(user) if !user.interjection)
            && !item.is_environment_context()
    })
}

fn is_keepable_tail_item(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::Assistant(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::BackendToolCall(_) => true,
        ConversationItem::User(user)
            if user.interjection && !item.is_environment_context() =>
        {
            true
        }
        ConversationItem::SystemReminder(r)
            if r.content.starts_with("The user sent a message while you were working:") =>
        {
            true
        }
        _ => false,
    }
}
```

Task 3's `UserItem.interjection` uses `#[serde(default, skip_serializing_if = "is_false")]`; therefore legacy `{"type":"user","content":"hi"}` remains a real User even though `prompt_index` is absent. Existing `ConversationItem::user("u")` stays a valid real-user compact anchor. Do not rewrite legacy fixtures to hide this compatibility requirement.

`apply_current_user_attachments`: find the **first** (not `rev()` last) `User` with `prompt_index == Some(prompt_index)` and append opening-turn blocks there. Steer mentions are already baked into that User at inject time (Task 3).

- [ ] **Step 1: Write failing test**

```rust
#[test]
fn last_user_index_skips_explicit_interjection_but_keeps_legacy_user() {
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::indexed_user("open", 1),
        ConversationItem::assistant("work", vec![]),
        ConversationItem::system_reminder(
            "The user sent a message while you were working:\n\nMake sure to complete any unfinished tasks from previous turns.",
        ),
        ConversationItem::interjection_user("steer"), // prompt_index None, interjection true
    ];
    assert_eq!(last_user_index(&items), Some(1));
    let out = assemble_compacted_history(&items, "sum").unwrap();
    assert!(matches!(&out[1], ConversationItem::User(u) if u.content == "open"));
    assert!(out.iter().any(|i| matches!(i, ConversationItem::User(u) if u.content == "steer")));
    assert!(out.iter().any(|i| matches!(
        i,
        ConversationItem::SystemReminder(r)
            if r.content.starts_with("The user sent a message while you were working:")
    )));
}
```

Add a second case built only from legacy unindexed real Users; `last_user_index` must select the last one and compact must retain it as the anchor. Working tail must keep the steer User **and** the inject reminder. Also assert `out[1]` is still the opening user (`"open"`).

- [ ] **Step 2: Run** `cargo test -p chat --offline --lib last_user_index_skips_explicit_interjection_but_keeps_legacy_user`

Expected: FAIL (compact still chooses/retains items using the old rules).

- [ ] **Step 3: Implement** real-user anchor, tail retention, and `apply_current_user_attachments` first-match. Add a turn-loop test that opening `@` stays on the indexed user and steer `@` is on the explicit interjection user.

- [ ] **Step 4: Run** `cargo test -p protocol --offline --lib user_item_deserializes_legacy_and_new_jsonl_lines`, `cargo test -p chat --offline --lib last_user_index`, `cargo test -p chat --offline --lib assemble`, then the new legacy/interjection test and mentions test.

Expected: PASS. Then any new mentions test in `turn_loop` by exact name.

- [ ] **Step 5: Commit** `fix(chat): compact around explicit interjections`

---

### Task 5: Delayed echo + start/steer events

**Files:**
- Modify: `crates/shell/src/session/events.rs`
- Modify: `crates/shell/src/session/actor.rs` (`start_turn` emits `PromptStarted`)
- Modify: `crates/nanobuild/src/session_ui/commands.rs` (`send_prompt(..., route)`, skip `echo_user` when `queue.busy()`)
- Modify: `crates/nanobuild/src/session_ui/overlay_build.rs` (`submit_skill_turn`: skip `echo_skill_user` when `queue.busy()`)
- Modify: `crates/nanobuild/src/session_ui/event_loop.rs` or `runtime.rs` (echoed id set)
- Modify: `crates/nanobuild/src/session_ui/runtime.rs` (`echoed: HashSet<String>`)
- Test: `crates/nanobuild/src/session_ui_tests.rs`

**Interfaces:**
- Consumes: Task 2–3 events
- Produces:

```rust
SessionEvent::PromptStarted {
    prompt_id: String,
    text: String,
    skill_name: Option<String>,
},
SessionEvent::PromptSteered { prompt_id: String, text: String },
```

`send_prompt(handle, text, route: FollowUpRoute) -> String` is the low-level submit. Add `route_for_submit(force_steer: bool)`: `SessionRuntime` stores `running_key: Option<TurnKey>` from the latest `PromptQueueState`; return `SteerCurrent { expected_target: running_key.clone() }` only when a key exists and either `force_steer` or `follow_up == Steer`, otherwise `Queue`. Echo timing still follows `queue.busy()`: only a truly idle submission echoes immediately; pending finish with `running_key=None` is still busy and must not echo. A stale key is safe because the actor validates it and downgrades on mismatch. Put `follow_up: FollowUpBehavior` on `SessionRuntime` here (default `Queue`); Task 6 wires its initial value from config and `/steer` writes it.

Event pump: on `PromptStarted`, if `echoed.insert(prompt_id)` then `echo_skill_user` when `skill_name` is `Some`, else `echo_user`. On `PromptSteered` (emitted only for a persisted id during lease resolve), if insert then `echo_user`. Idle start also emits `PromptStarted` — the set prevents double echo. `submit_skill_turn` must **not** call `echo_skill_user` when `queue.busy()`.

`begin_turn`: unchanged idle path (`!queue.busy()`). Inject does not `begin_turn`.

- [ ] **Step 1: Write failing tests** in `session_ui_tests.rs`:
  - `mid_turn_submit_does_not_echo_until_started`: busy queue, `handle_line("later")`, dump users do not contain `later` until `PromptStarted` / `PromptSteered`.
  - `mid_turn_skill_does_not_echo_until_started`: busy queue, invoke a skill; no `echo_skill_user` until `PromptStarted { skill_name: Some(_) }`.

Keep `mid_turn_can_submit` true.

- [ ] **Step 2: Run** `cargo test -p nanobuild --offline --lib mid_turn_submit_does_not_echo_until_started`

Expected: FAIL (today echoes immediately).

- [ ] **Step 3: Implement** events, `send_prompt` route arg, skip echo, dedupe set. Update test `SessionCommand` matches with `route` / new lease variants (`_ => {}` or explicit).

- [ ] **Step 4: Run** `cargo test -p nanobuild --offline --lib mid_turn_submit_does_not_echo_until_started` then `cargo test -p nanobuild --offline --lib mid_turn_skill_does_not_echo_until_started`

Expected: PASS.

- [ ] **Step 5: Commit** `fix(tui): echo queued prompts only when they start or steer`

---

### Task 6: `/steer`, footer, Help, status

**Files:**
- Modify: `crates/nanobuild/src/input.rs` (`SlashCommand::Steer`, parse, `BUILTIN_SLASH_NAMES`)
- Modify: `crates/nanobuild/src/tui/slash.rs` (`COMMANDS` after `/queue`, Help keyboard)
- Modify: `crates/nanobuild/src/session_ui/commands.rs` (`/steer` toggle + `write_follow_up_behavior`)
- Modify: `crates/nanobuild/src/session_ui/runtime.rs` (`follow_up: FollowUpBehavior`)
- Modify: `crates/nanobuild/src/session_ui/mod.rs` (`SessionUiOptions.follow_up_behavior` and compatibility defaults)
- Modify: `crates/nanobuild/src/session_ui/event_loop.rs` (thread option through loop constructors)
- Modify: `crates/nanobuild/src/lib.rs` (pass `cfg.follow_up_behavior` before/alongside moved config fields)
- Modify: `crates/nanobuild/tests/mcp_config.rs` and every `SessionUiOptions {` literal
- Modify: `crates/nanobuild/src/session_ui/overlay_build.rs` (`status_overlay_from` add `follow-up`)
- Modify: `crates/nanobuild/src/ui/session_view.rs` (`set_follow_up_behavior`, default no-op)
- Modify: `crates/nanobuild/src/tui/app.rs` (store flag)
- Modify: `crates/nanobuild/src/tui/render.rs` (`render_footer(..., steer: bool)`)
- Test: `input.rs` parse tests, `render.rs` footer test, `session_ui_tests.rs` toast + write

**Interfaces:**
- Consumes: Task 1 `write_follow_up_behavior`, Task 5 `send_prompt(..., route)`
- Produces: Enter while `running_key.is_some()` uses `SteerCurrent { expected_target: running_key }` iff `follow_up == Steer`

Toast copy exact:
- `steer on · inject follow-ups mid-turn`
- `steer off · queue until turn ends`

`/steer` with args → `InvalidUsage { command: "/steer", usage: "/steer" }`. Busy allowed.

Footer: `grok-4 · default · steer · queued 2` only when steer on. `render_footer(model, bypass, accept_edits, queued, steer)`.

Help Keyboard: add `Ctrl+Enter / Ctrl+O` → `steer into current turn`; Enter → `submit; queue or steer while turn running`.

`/status` row `follow-up` = `queue` | `steer`.

- [ ] **Step 1: Write failing tests** `parse_steer_toggle`, `footer_includes_steer_mode`, `steer_slash_writes_config_and_toasts`, and `session_ui_options_threads_initial_follow_up_behavior`.

- [ ] **Step 2: Run** `cargo test -p nanobuild --offline --lib parse_steer_toggle`

Expected: FAIL.

- [ ] **Step 3: Implement** slash, options/event-loop/lib wiring from `AppConfig` to runtime, compatibility constructors defaulting to Queue, toggle, footer, help, status. Wire `handle_line` route from `follow_up`; do not reparse config inside UI startup.

- [ ] **Step 4: Run** the four tests by exact name (separate cargo invocations), plus `cargo check -p nanobuild --offline`.

- [ ] **Step 5: Commit** `feat(tui): toggle steer follow-up from /steer`

---

### Task 7: Ctrl+Enter / Ctrl+O and queue-pane keys

**Files:**
- Modify: `crates/nanobuild/src/ui/input_event.rs` (`SteerSubmit`, `QueueSteer(String)`)
- Modify: `crates/nanobuild/src/tui/app.rs` (`handle_input_key`: Ctrl+Enter **before** bare Enter; `ctrl_char(..., 'o')` → `SteerSubmit`)
- Modify: `crates/nanobuild/src/tui/overlays/queue.rs`
- Modify: `crates/nanobuild/src/tui/overlays/permission.rs` (Ctrl+Enter noop)
- Modify: `crates/nanobuild/src/tui/overlays/mod.rs` (queue compact footer string)
- Modify: `crates/nanobuild/src/session_ui/input.rs` (`dispatch_input`)
- Modify: `crates/nanobuild/src/tui/app.rs` `footer_context_hint` queue line
- Modify: `README.md`, `README.zh-CN.md`
- Test: `app.rs` unit tests for keys; `overlays/queue.rs` tests

**Interfaces:**
- Consumes: Task 2 `QueueSteer`, Task 5–6 submit/inject
- Produces:

```rust
InputEvent::SteerSubmit,      // composer: force inject if running and non-empty; else same as Enter
InputEvent::QueueSteer(String),
```

Composer `SteerSubmit`:
- Idle: same as submitting the line (no envelope).
- `running_key=Some(key)` + non-empty: `send_prompt(text, FollowUpRoute::SteerCurrent { expected_target: key })`, clear input, no echo.
- `running_key=Some(key)` + empty: dispatch `QueueSteer { prompt_id: head, expected_target: key }`; no key or no row is noop.
- Busy with `running_key=None` (admission already closed) + non-empty: submit `Queue` without echo; empty is noop.

Queue pane `handle_key`:
- If `key.code == KeyCode::Enter && key.modifiers.contains(CONTROL)` → UI event `QueueSteer(id)` (**not** Send now); session_ui attaches its latest `running_key`, otherwise noop.
- If `ctrl_char('o')` → the same UI event **before** `overlay_blocks_modified_char`.
- Bare Enter still `QueueSendNow`.

Queue footer hint: `↑/↓ · j/k reorder · e edit · d delete · Enter send now · Ctrl+Enter steer · Esc`. Narrow compact in `app.rs`: `Enter send · Ctrl+Enter steer · Esc close · ↑↓ · j/k · e · d`.

Row detail: `leased` → `"steering"`; otherwise `inject` → `"steer"` (both win over `"skill"`). Leased rows ignore edit/delete/Send-now/duplicate-steer keys until resolve; if any row is leased, all reorder keys noop. Actor enforces the same locks against stale UI events.

README (EN + ZH): mid-turn Enter queues without drawing a user bubble; `/steer` writes config; Ctrl+Enter / Ctrl+O injects; pane Ctrl+Enter steers the selected row.

- [ ] **Step 1: Write failing tests**
  - `ctrl_enter_while_running_is_steer_submit`
  - `ctrl_o_is_steer_submit`
  - `queue_pane_ctrl_enter_is_queue_steer_not_send_now`
  - `queue_pane_ctrl_o_is_queue_steer`
  - `queue_pane_bare_enter_still_send_now`
  - `permission_ctrl_enter_does_not_confirm`

- [ ] **Step 2: Run** `cargo test -p nanobuild --offline --lib queue_pane_ctrl_enter_is_queue_steer_not_send_now`

Expected: FAIL (today Ctrl+Enter is Send now).

- [ ] **Step 3: Implement** keys, dispatch, badge, hints, README. Permission overlay: `KeyCode::Enter` with CONTROL is `None` (not `submit_selection`). slash/@ overlays still do not emit `SteerSubmit`. Ctrl+M remains Enter (`ctrl_char(..., 'm')` must not bind steer — existing test `ctrl_char(..., 'm') must not bind /model`).

- [ ] **Step 4: Run** each new test name separately, plus `cargo test -p nanobuild --offline --lib empty_input_up_opens_queue_pane_when_queued`

Expected: PASS.

- [ ] **Step 5: Commit** `feat(tui): bind ctrl-enter to mid-turn steer`

---

### Task 8: Adversarial race matrix and final verification

**Files:** tests only unless a failure exposes a bug.

- `crates/shell/tests/turn_loop.rs`
- `crates/shell/tests/cancel.rs`
- `crates/chat/src/compact.rs` / `crates/chat/tests/persist.rs`
- `crates/nanobuild/src/session_ui_tests.rs`

- [ ] **Step 1: Add a deterministic final-boundary gate** between the worker's last empty lease and actor `TurnFinished`; prove a steer admitted there becomes an ordinary queued turn and never appears in the next turn's first request.
- [ ] **Step 1a: Add a stale-capability gate** where UI captures A's `running_key`, actor finishes A and starts B, then receives Prompt/QueueSteer carrying A. Prompt becomes ordinary waiting and QueueSteer is noop; neither may bind B.
- [ ] **Step 2: Add cancellation gates** after lease, during attachment preparation, immediately before atomic batch, immediately after batch commit, and after `mark_persisted` but before `ResolveSteerLease`. Deliver Ctrl+C, Send now, and `TurnFinished` before resolve; prove the actor delays terminal transition, every completion oneshot resolves exactly once, and a persisted row is never requeued.
- [ ] **Step 3: Add failure injection** for batch rewrite/append. Reload JSONL and prove there is no orphan reminder, half User, lost current row, reordered queue row, or `RecvError` on successful steer.
- [ ] **Step 4: Add terminal-error cases** for sampler error, provider-state validation error, and tool-stop error with a targeted steer. Each steer must downgrade to waiting in its existing deque position.
- [ ] **Step 5: Add legacy persistence coverage** loading an unindexed User from schema-v1/v2 JSONL, then compacting before any new indexed prompt. It must remain the real-user anchor.
- [ ] **Step 6: Run focused crate suites:**

  ```text
  cargo test -p protocol --offline
  cargo test -p chat --offline
  cargo test -p shell --offline --test turn_loop
  cargo test -p shell --offline --test cancel
  cargo test -p nanobuild --offline
  ```

- [ ] **Step 7: Run final workspace checks:**

  ```text
  cargo fmt --all -- --check
  cargo test --workspace --offline
  cargo clippy --workspace --all-targets --offline -- -D warnings
  git diff --check
  ```

- [ ] **Step 8: Commit** `test(session): cover steer admission and resolve races`

---

## Spec coverage

| Spec | Task |
| --- | --- |
| Default queue, persist `/steer` | 1, 6 |
| One actor FIFO + target-bound in-place lease | 2 |
| Actor-owned queue, persisted-subset lease resolve | 2, 3 |
| Safe points including Empty / stationarity / max turns | 3 |
| Final admission close; late/error downgrade | 2, 8 |
| Atomic Reminder + User batch | 3, 8 |
| Explicit `Steered` reply; no skill Failed | 2, 3 |
| Explicit interjection marker; legacy compact anchor | 3, 4, 8 |
| Compact opening user; tail keeps steer User + reminder | 4 |
| Mentions per User | 3 (bake steer), 4 (opening first) |
| No mid-turn echo (prompt and skill) | 5 |
| Send now/Ctrl+C pending transition and lease resolve | 2, 3, 8 |
| Footer / Help / status | 6 |
| Ctrl+Enter / Ctrl+O; pane ≠ Send now; permission noop | 7 |
| Send now still cancels; Ctrl+C drops queue | 2, 3, 8 |
| README | 7 |
| Full crate/workspace verification | 8 |

## Out of plan

- Combine follow-ups, ACP/leader, local drip-feed, settings modal, first-queue teaching toast.
