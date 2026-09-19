# Follow-up Queue and Steer Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Mid-turn Enter queues without echoing a user bubble; `/steer` and Ctrl+Enter/Ctrl+O inject at the next turn-loop safe point without cancelling the running turn.

**Architecture:** One actor FIFO with per-item `inject`. The turn worker never shares the deque; it asks the actor via `TakePendingSteers` / `Requeue`. Injected users use `prompt_index: None` so compact and rewind keep the opening user as the turn anchor.

**Tech Stack:** Rust workspace (`shell`, `chat`, `nanobuild`); existing `turn_loop` scripted sampler; `toml_edit` + `write_config_atomic`.

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-19-follow-up-queue-steer-design.md`
- Default `follow_up_behavior = "queue"`; illegal toml values → queue. No CLI/env flag.
- Do not wrap steer text in `<user_query>`. Reminder + raw User only.
- Do not combine consecutive follow-ups. Do not abort `drain_sample` / tools / compact.
- `SkillPrompt` is never submitted with `inject: true`.
- One cargo invocation, at most one TESTNAME: `cargo test -p <crate> --offline --lib <filter>` or `--test turn_loop <filter>`.
- Stage explicit paths. Commit format `<type>: <description>`. No co-author trailer.
- Queue pane Enter without Ctrl remains Send now even when steer mode is on.
- `Cancel { drop_queue: false }` and `queue_send_now` set `inject = false` on **every remaining** queued row.
- Permission overlay: Ctrl+Enter / Ctrl+O are noops (do not confirm).
- Mid-turn skill must not `echo_skill_user` until `PromptStarted`.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/config.rs` | `FollowUpBehavior`, load/write `follow_up_behavior` |
| `crates/shell/src/session/events.rs` | `QueuedPromptView.inject`, `PromptStarted` / `PromptSteered` |
| `crates/shell/src/session/commands.rs` | `Prompt.inject`, `QueueSteer`, `TakePendingSteers`, `Requeue`, `PendingSteer` |
| `crates/shell/src/session/actor.rs` | Flag, take, requeue; Send now 清整队 `inject`；oneshot 在写入成功后才 drop |
| `crates/shell/src/session/spawn.rs` | Put `cmd_tx` on `TurnCtx` |
| `crates/shell/src/session/mod.rs` | `TurnCtx.cmd_tx` |
| `crates/shell/src/session/steer.rs` | Reminder constants + `inject_pending_steers` |
| `crates/shell/src/session/turn.rs` | Safe-point calls, mention bind |
| `crates/shell/src/session/stationarity.rs` | `IdenticalToolCallRun::reset` |
| `crates/chat/src/compact.rs` | `last_user_index` skips `prompt_index == None`; tail keeps steer User + inject reminder |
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
) -> Result<(), SkillsDisabledError>;
```

`AppConfig` gains `pub follow_up_behavior: FollowUpBehavior`. `FileConfig` gains `follow_up_behavior: Option<String>`. `load_config_with_dir` parses with `FollowUpBehavior::parse`; missing/garbage → `Queue`. `write_follow_up_behavior` mirrors `write_skills_disabled`: `toml_edit` set top-level string, create file if missing, keep other keys, `0600` if `api_key` present.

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

### Task 2: Actor inject flag, take, requeue

**Files:**
- Modify: `crates/shell/src/session/events.rs` (`QueuedPromptView`)
- Modify: `crates/shell/src/session/commands.rs`
- Modify: `crates/shell/src/session/actor.rs`
- Modify: `crates/shell/src/session/mod.rs` (`TurnCtx.cmd_tx`)
- Modify: `crates/shell/src/session/spawn.rs`
- Modify: every `SessionCommand::Prompt {` / `QueuedPromptView {` literal (add `inject: false`)
- Test: `crates/shell/tests/turn_loop.rs`
- Also: `TurnCtx {` literals in `host.rs` (via spawn), `tool_calls.rs` tests, `mcp_policy.rs`, `tool_lifecycle.rs`, `skills_history.rs` — give them a dummy `cmd_tx`

**Interfaces:**
- Consumes: Task 1 not required
- Produces:

```rust
// QueuedPromptView
pub struct QueuedPromptView {
    pub prompt_id: String,
    pub preview: String,
    pub text: String,
    pub kind: QueuedKind,
    pub inject: bool,
}

pub struct PendingSteer {
    pub prompt_id: String,
    pub request: TurnRequest,
    pub respond_to: oneshot::Sender<TurnOutcome>,
}

// SessionCommand additions / changes
Prompt { prompt_id, text, inject: bool, respond_to },
QueueSteer { prompt_id: String },
TakePendingSteers { respond_to: oneshot::Sender<Vec<PendingSteer>> },
Requeue { items: Vec<PendingSteer>, inject: bool },
```

`QueuedPrompt` in actor gains `inject: bool`. `enqueue_prompt(..., inject)`. Idle `Prompt` still `start_turn` even if `inject == true` (no envelope). `QueueSteer`: if `running` is `None`, ignore; else set that row's `inject = true` and `publish_queue_state`. Already true → noop.

`take_pending_steers`: drain FIFO, collect `inject == true` as `PendingSteer` (oneshot still on the struct; **do not** drop until inject `push_item` succeeds in Task 3), leave `inject == false` in place, publish. Compact mailbox: answer `Ok(vec![])` **without** taking.

`requeue`: append items with the given `inject` flag (persist-failure path uses `false`).

`clear_queued_inject`: set `inject = false` on every queued row. Call it from `queue_send_now` (after moving the selected row to the front) and from `Cancel { drop_queue: false }` **before** `cancel_running`. `drop_queue: true` still `fail_queue` (cancels oneshots) and does not need this.

Idle `start_turn` never looks at `inject` (no envelope).

`TurnCtx` gains `pub cmd_tx: mpsc::UnboundedSender<SessionCommand>`. In `spawn`, create the channel **before** moving `turn_ctx` into the actor and assign `turn_ctx.cmd_tx = cmd_tx.clone()`.

- [ ] **Step 1: Write failing tests** in `turn_loop.rs` using existing `spawn_session` + `ScriptedResponse::Gated`:

```rust
#[tokio::test]
async fn queue_steer_marks_inject_without_starting() {
    // Gate A's first sample. Prompt B { inject: false }. QueueSteer { "B" }.
    // Drain events until PromptQueueState { running: Some("A"), queued } has
    // queued[0].prompt_id == "B" && queued[0].inject.
    // assert!(matches!(b_rx.try_recv(), Err(TryRecvError::Empty)));
}

#[tokio::test]
async fn take_pending_steers_extracts_inject_rows_in_arrival_order() {
    // Gate A. Enqueue W (inject false), S1 (true), W2 (false), S2 (true).
    // TakePendingSteers oneshot → ids [S1, S2].
    // Next PromptQueueState queued ids == [W, W2], both inject == false.
}

#[tokio::test]
async fn send_now_clears_inject_on_remaining_rows() {
    // Gate A. Enqueue W (false), S (true). QueueSendNow { "W" } (cancels A).
    // After TurnEnded A and PromptQueueState for W running:
    // remaining queued must all have inject == false (S is waiting, not in W's first sample).
}

#[tokio::test]
async fn queue_steer_ignored_when_idle() {
    // No running turn. QueueSteer { "missing" } is a no-op (no panic, no queue).
}
```

- [ ] **Step 2: Run** `cargo test -p shell --offline --test turn_loop queue_steer_marks_inject_without_starting`

Expected: FAIL (unknown field / command).

- [ ] **Step 3: Implement** structs, actor methods (`clear_queued_inject`, take, requeue, QueueSteer), mailbox arms (main loop **and** compact inner loop). Fix every `Prompt {` literal: `inject: false`. Fix `QueuedPromptView {` literals: `inject: false`. Dummy `cmd_tx` in TurnCtx test fixtures.

- [ ] **Step 4: Run** separately: `queue_steer_marks_inject_without_starting`, `take_pending_steers_extracts_inject_rows_in_arrival_order`, `send_now_clears_inject_on_remaining_rows`, then `cargo check -p nanobuild --offline`

Expected: PASS / clean.

- [ ] **Step 5: Commit** `feat(session): mark and take injectable queued prompts`

---

### Task 3: Inject at turn-loop safe points

**Files:**
- Create: `crates/shell/src/session/steer.rs`
- Modify: `crates/shell/src/session/mod.rs` (`mod steer`)
- Modify: `crates/shell/src/session/turn.rs`
- Modify: `crates/shell/src/session/stationarity.rs`
- Modify: `crates/shell/src/session/actor.rs` (oneshot stays on `PendingSteer` until Task 3 drops it after a successful `push_item`)
- Test: `crates/shell/tests/turn_loop.rs`

**Interfaces:**
- Consumes: `TakePendingSteers`, `Requeue`, `TurnCtx.cmd_tx` from Task 2
- Produces:

```rust
// steer.rs
pub const INTERJECTION_NOTE: &str = "The user sent a message while you were working:";
pub const UNFINISHED_TASKS_REMINDER: &str =
    "Make sure to complete any unfinished tasks from previous turns.";

pub fn interjection_reminder() -> String {
    format!("{INTERJECTION_NOTE}\n\n{UNFINISHED_TASKS_REMINDER}")
}

pub(crate) async fn inject_pending_steers(ctx: &TurnCtx) -> Result<bool, ChatError>
```

`inject_pending_steers`:
1. `let (tx, rx) = oneshot::channel(); ctx.cmd_tx.send(TakePendingSteers { respond_to: tx });`
2. `let items = rx.await.unwrap_or_default();` if empty, `return Ok(false);`
3. For each item, `attach_mentions` on prompt/original_input; `push_item(SystemReminder(interjection_reminder()))`; `push_item(User { content: raw (+ baked mention blocks), prompt_index: None, ... })`; emit `PromptSteered { prompt_id, text: raw }`; **drop** `respond_to` without `send`. Skill rows: do **not** emit `SkillInvocationUpdated`.
4. On persist error: `Requeue { items: remaining, inject: false }`; return `Err`.
5. Return `Ok(true)` if any wrote. Caller then `identical_tool_calls.reset()`.

Call sites in `process_conversation_turn`:
- Loop top, **before** `run_len >= hard_stop_threshold` return.
- Before `return TurnOutcome::Completed`.
- Before `return TurnOutcome::Empty`.
- Before `return TurnOutcome::StationarityEnded`.
- Before `return TurnOutcome::MaxTurnsReached` (do not increment `tool_turn_count` for the inject itself).
- Do **not** call during `drain_sample`, `execute_tool_calls`, or `compact_chat`. After those return to loop top / Completed, the calls above cover it.

`IdenticalToolCallRun::reset(&mut self) { *self = Self::default(); }`

Idle start_turn of a previously inject-marked row that was **not** taken (e.g. QueueSteer then Send now cleared the flag) stays a normal prompt with no envelope.

- [ ] **Step 1: Write failing tests**

```rust
#[tokio::test]
async fn steer_injects_after_tool_batch_not_during_sample() {
    // Script: first sample returns one bash tool_call; second sample returns text "after-steer".
    // Gate the first sample. Prompt { id: "S", inject: true, text: "steer-me" } while gated.
    // Probe the first ConversationRequest: no item content contains "steer-me".
    // Release. Second request items contain reminder prefix and a User "steer-me"
    // with prompt_index == None. No TurnEnded { prompt_id: "S" }.
    // s_rx.await is RecvError. A's oneshot is Completed { "after-steer" }.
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
    // with Prompt { inject: true, "stop" } queued before the last tool return.
    // Outcome is not StationarityEnded until the model has seen User "stop".
}

#[tokio::test]
async fn inject_persist_failure_requeues_unwritten() {
    // Two inject rows. Fail the second push_item (or fail chat after the first User).
    // First reminder+User remain in items. Remaining row is back on queued with inject == false.
}

#[tokio::test]
async fn skill_row_inject_does_not_emit_skill_failed() {
    // Enqueue SkillPrompt while A runs. QueueSteer that id. After inject, no
    // SkillInvocationUpdated { outcome: Failed | Cancelled } for that prompt_id.
}
```

- [ ] **Step 2: Run** `cargo test -p shell --offline --test turn_loop steer_injects_after_tool_batch_not_during_sample`

Expected: FAIL.

- [ ] **Step 3: Implement** `steer.rs`, call sites, reset, mention bake-in for steer User content.

- [ ] **Step 4: Run** each new test name separately (`steer_injects_after_tool_batch_not_during_sample`, `steer_before_completed_continues_turn`, `stationarity_hard_stop_injects_first`, `inject_persist_failure_requeues_unwritten`, `skill_row_inject_does_not_emit_skill_failed`), then `cargo test -p shell --offline --test turn_loop second_prompt_queues_and_runs_after_first`

Expected: PASS (queue path unchanged).

- [ ] **Step 5: Commit** `feat(shell): inject steered prompts at turn safe points`

---

### Task 4: Compact anchor and opening-user mentions

**Files:**
- Modify: `crates/chat/src/compact.rs` (`last_user_index`, `is_keepable_tail_item`)
- Modify: `crates/shell/src/session/turn.rs` (`apply_current_user_attachments`)
- Test: `crates/chat/src/compact.rs` unit tests; `crates/shell/tests/turn_loop.rs` mention/compact if present

**Interfaces:**
- Consumes: steer User with `prompt_index: None` from Task 3
- Produces:

```rust
pub fn last_user_index(items: &[ConversationItem]) -> Option<usize> {
    items.iter().rposition(|item| {
        matches!(item, ConversationItem::User(user) if user.prompt_index.is_some())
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
            if user.prompt_index.is_none() && !item.is_environment_context() =>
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

Existing compact unit tests already use `indexed_user` for real turns. If any fixture used `ConversationItem::user("u")` as the compact **anchor**, change that fixture to `indexed_user`, do not weaken `last_user_index`.

`apply_current_user_attachments`: find the **first** (not `rev()` last) `User` with `prompt_index == Some(prompt_index)` and append opening-turn blocks there. Steer mentions are already baked into that User at inject time (Task 3).

- [ ] **Step 1: Write failing test**

```rust
#[test]
fn last_user_index_skips_unindexed_steer_user() {
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::indexed_user("open", 1),
        ConversationItem::assistant("work", vec![]),
        ConversationItem::system_reminder(
            "The user sent a message while you were working:\n\nMake sure to complete any unfinished tasks from previous turns.",
        ),
        ConversationItem::user("steer"), // prompt_index None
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

Working tail must keep the steer User **and** the inject reminder. Today `select_working_tail` drops both; this test fails until `is_keepable_tail_item` changes. Also assert `out[1]` is still the opening user (`"open"`).

- [ ] **Step 2: Run** `cargo test -p chat --offline --lib last_user_index_skips_unindexed_steer_user`

Expected: FAIL (`last_user_index` is `Some(4)` today because the unindexed steer User is treated as the anchor).

- [ ] **Step 3: Implement** `last_user_index` skip, `is_keepable_tail_item` keep steer User + inject reminder, `apply_current_user_attachments` first-match. Add a turn_loop test that opening `@` stays on the indexed user and steer `@` is on the unindexed user.

- [ ] **Step 4: Run** `cargo test -p chat --offline --lib last_user_index` then `cargo test -p chat --offline --lib assemble` then `cargo test -p chat --offline --lib last_user_index_skips_unindexed_steer_user`

Expected: PASS. Then any new mentions test in `turn_loop` by exact name.

- [ ] **Step 5: Commit** `fix(chat): keep compact anchor on indexed opening user`

---

### Task 5: Delayed echo + start/steer events

**Files:**
- Modify: `crates/shell/src/session/events.rs`
- Modify: `crates/shell/src/session/actor.rs` (`start_turn` emits `PromptStarted`)
- Modify: `crates/nanobuild/src/session_ui/commands.rs` (`send_prompt(..., inject)`, skip `echo_user` when `queue.busy()`)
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

`send_prompt(handle, text, inject: bool) -> String`. Idle: `echo_user` + insert id into `echoed`. Busy: no echo; `inject` is `self.follow_up == FollowUpBehavior::Steer`. Put `follow_up: FollowUpBehavior` on `SessionRuntime` here (default `Queue`); Task 6 loads it from config and `/steer` writes it.

Event pump: on `PromptStarted`, if `echoed.insert(prompt_id)` then `echo_skill_user` when `skill_name` is `Some`, else `echo_user`. On `PromptSteered`, if insert then `echo_user`. Idle start also emits `PromptStarted` — the set prevents double echo. `submit_skill_turn` must **not** call `echo_skill_user` when `queue.busy()`.

`begin_turn`: unchanged idle path (`!queue.busy()`). Inject does not `begin_turn`.

- [ ] **Step 1: Write failing tests** in `session_ui_tests.rs`:
  - `mid_turn_submit_does_not_echo_until_started`: busy queue, `handle_line("later")`, dump users do not contain `later` until `PromptStarted` / `PromptSteered`.
  - `mid_turn_skill_does_not_echo_until_started`: busy queue, invoke a skill; no `echo_skill_user` until `PromptStarted { skill_name: Some(_) }`.

Keep `mid_turn_can_submit` true.

- [ ] **Step 2: Run** `cargo test -p nanobuild --offline --lib mid_turn_submit_does_not_echo_until_started`

Expected: FAIL (today echoes immediately).

- [ ] **Step 3: Implement** events, `send_prompt` inject arg, skip echo, dedupe set. Update test `SessionCommand` matches with `inject` / new variants (`_ => {}` or explicit).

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
- Modify: `crates/nanobuild/src/session_ui/overlay_build.rs` (`status_overlay_from` add `follow-up`)
- Modify: `crates/nanobuild/src/ui/session_view.rs` (`set_follow_up_behavior`, default no-op)
- Modify: `crates/nanobuild/src/tui/app.rs` (store flag)
- Modify: `crates/nanobuild/src/tui/render.rs` (`render_footer(..., steer: bool)`)
- Test: `input.rs` parse tests, `render.rs` footer test, `session_ui_tests.rs` toast + write

**Interfaces:**
- Consumes: Task 1 `write_follow_up_behavior`, Task 5 `send_prompt(..., inject)`
- Produces: Enter while busy uses `inject: follow_up == Steer`

Toast copy exact:
- `steer on · inject follow-ups mid-turn`
- `steer off · queue until turn ends`

`/steer` with args → `InvalidUsage { command: "/steer", usage: "/steer" }`. Busy allowed.

Footer: `grok-4 · default · steer · queued 2` only when steer on. `render_footer(model, bypass, accept_edits, queued, steer)`.

Help Keyboard: add `Ctrl+Enter / Ctrl+O` → `steer into current turn`; Enter → `submit; queue or steer while turn running`.

`/status` row `follow-up` = `queue` | `steer`.

- [ ] **Step 1: Write failing tests** `parse_steer_toggle`, `footer_includes_steer_mode`, `steer_slash_writes_config_and_toasts`.

- [ ] **Step 2: Run** `cargo test -p nanobuild --offline --lib parse_steer_toggle`

Expected: FAIL.

- [ ] **Step 3: Implement** slash, runtime field loaded from `AppConfig` at session start, toggle, footer, help, status. Wire `handle_line` inject from `follow_up`.

- [ ] **Step 4: Run** the three tests by exact name (separate cargo invocations).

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
- Running + non-empty: `send_prompt(text, inject: true)`, clear input, no echo.
- Running + empty: `QueueSteer` on queue head if any, else noop.

Queue pane `handle_key`:
- If `key.code == KeyCode::Enter && key.modifiers.contains(CONTROL)` → `QueueSteer(id)` (**not** Send now).
- If `ctrl_char('o')` → `QueueSteer(id)` **before** `overlay_blocks_modified_char`.
- Bare Enter still `QueueSendNow`.

Queue footer hint: `↑/↓ · j/k reorder · e edit · d delete · Enter send now · Ctrl+Enter steer · Esc`. Narrow compact in `app.rs`: `Enter send · Ctrl+Enter steer · Esc close · ↑↓ · j/k · e · d`.

Row detail: `inject` → `"steer"` (wins over `"skill"`).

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

## Spec coverage

| Spec | Task |
| --- | --- |
| Default queue, persist `/steer` | 1, 6 |
| One FIFO + `inject` | 2 |
| Actor-only queue, `TakePendingSteers` / `Requeue` | 2, 3 |
| Safe points including Empty / stationarity / max turns | 3 |
| Reminder + User, `prompt_index: None` | 3 |
| Drop oneshot; no skill Failed on inject | 3 |
| Compact opening user; tail keeps steer User + reminder | 4 |
| Mentions per User | 3 (bake steer), 4 (opening first) |
| No mid-turn echo (prompt and skill) | 5 |
| Send now clears remaining `inject` | 2 |
| Footer / Help / status | 6 |
| Ctrl+Enter / Ctrl+O; pane ≠ Send now; permission noop | 7 |
| Send now still cancels; Ctrl+C drops queue | unchanged, regression in 3–7 |
| README | 7 |

## Out of plan

- Combine follow-ups, ACP/leader, local drip-feed, settings modal, first-queue teaching toast.
