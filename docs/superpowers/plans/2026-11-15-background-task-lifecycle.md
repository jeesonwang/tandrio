# Background Task Lifecycle & Management Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close every gap in Tandrio's local Bash background-task lifecycle across two ordered delivery milestones: Phase 1 (lifecycle reliability: PGID ownership without premature reaping, bounded pipe drain, explicit timeout contracts + 10h default background max runtime `DEFAULT_BACKGROUND_MAX_RUNTIME`, private sidecar logs with atomic quotas and pagination, single-coordinator model delivery with `BackgroundTaskNotice` deduplication, synthetic wakes without fake user items, branch-aware `/rewind` + `CheckpointTaint::BackgroundTask`, compaction priority, bounded headless/session shutdown, and default receipt timeouts on all `SessionHandle` `oneshot` awaits) and Phase 2 (user management: `/tasks` overlay with grouped state/log pagination/stop and `Ctrl+B` strict-precondition atomic foreground-to-background transfer).

**Architecture:** Preserve the workspace dependency DAG (`protocol -> sampler / tools -> chat -> shell -> tandrio`) and layer responsibilities bottom-up: `protocol` owns `BackgroundTaskNotice` (with distinct `StoppedByUser` / `StoppedByModel` origins) + tool-group reordering; `sampler` accounts for `BackgroundTaskNotice` in budget estimation; `tools` owns un-reaped `std::process::Child` + POSIX `waitid(WNOWAIT)` PGID ownership, unified `Starting -> Running -> Draining -> Terminal` convergence, `TaskLogStore` sidecar storage/quiesce/quotas/pagination, single-knob `block_until_ms` on `BashArgs` (omitting `background`/`is_background`) + `DEFAULT_BACKGROUND_MAX_RUNTIME = 10h` backstop, `ToolContext`/`ToolBridge` `call_id` propagation, and `BashRegistry` call-scoped atomic transfer with RAII cleanup; `chat` owns `NoticeBook` deduplication, notice sequence/anchor consistency (`actor.rs`/`usage.rs`/`persist.rs`), compaction/rewind retention, non-blocking `CheckpointTaint::BackgroundTask`, and sidecar-first deletion in `remove_session_artifacts`; `shell` owns ordered `TaskStarted`/`TaskCompleted` emission, `SessionActor`'s single `Pending -> Reserved -> Delivered | DiscardedBranch` coordinator, synthetic `BackgroundWakeStarted` turns with `PromptQueueState` alignment, rewind/compact select synchronization, ID-based `/rewind` proof resets, backward-compatible concurrent shutdown (`shutdown()` + `shutdown_with_report()`), and bounded default receipt timeouts across all `SessionHandle` `oneshot`/`ShutdownGate` awaits; `tandrio` owns config, session-replacement bounded cleanup (`/new`/`/resume`/`/clear`), headless shutdown diagnostics/exit code `0 -> 1`, TUI idempotent completion lines, `/tasks` overlay (`x`/`s`/`Delete` stop keys), and `Ctrl+B` gating in `handle_input_key`.

**Tech Stack:** Rust workspace (`protocol`, `sampler`, `tools`, `chat`, `shell`, `tandrio`), Tokio (`process`, `sync`, `time`, `fs`, `net::unix::pipe`, `task::spawn_blocking`), `libc` (`waitid`, `kill`), Serde / Schemars, Ratatui / Crossterm.

**Spec:** `docs/superpowers/specs/2026-11-14-background-task-lifecycle-design.md`

---

## Global Constraints

- **Offline Cargo & target dir:** Run every Cargo command with `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target` and `--offline`. Always run targeted per-crate tests (`cargo test -p <crate> ... --offline`) plus `cargo check --workspace --tests --offline` when enum/API signatures cross crate boundaries; do NOT run `cargo test --workspace`.
- **No reverse dependencies:** Never add dependencies upward across `protocol -> tools -> chat -> shell -> tandrio`. Placing `TaskLogStore` / `remove_task_sidecar_dir` inside `tools` lets `chat::persist::remove_session_artifacts` invoke it directly without circular deps.
- **Explicit public-struct & API compatibility:** Existing UI and rail tests construct `tools::RunningTaskSnapshot { id, command }`, `crate::ui::RewindPick { prompt_index, preview }`, and `crate::ui::OverlayOpen::RewindConfirm { target, preview }` struct literals directly, and 30+ callers call `SessionHandle::shutdown(&self) -> Result<(), String>`. Keep those existing field shapes and `shutdown()` signature intact (add `TaskRecordSnapshot`, `SessionHandle::shutdown_with_report`, and side-channel rewind advisory helpers instead). For `tools::BackgroundTask` literal sites in `crates/tools/src/implementations/bash.rs`, `crates/shell/src/session/compact.rs`, and `crates/tandrio/src/tui/app/tests/rail.rs`, migrate all 3 sites to a clean constructor helper in Task 2.
- **Intentional behavior changes vs existing tests:**
  - `BashArgs` removes `background` and `is_background` in favor of `block_until_ms` (`0` = immediate background, `> 0` = wait then background).
  - `block_until_ms > 0` without positive `timeout` NO LONGER inherits the 120s foreground deadline; instead, every background task (`block_until_ms = 0`, `block_until_ms > 0` handoff, or `Ctrl+B` transfer) without an explicit positive `timeout` uses `DEFAULT_BACKGROUND_MAX_RUNTIME = Duration::from_secs(36_000)` (`10h`, configurable on `BashTool` for fast tests) so deadlocked tasks are terminated (`TerminationReason::TimedOut`), release their active slot out of 32, and notify the model. Update `BashArgs::timeout` schema wording, `BashTool::description()`, `crates/agent/templates/prompt.md`, and obsolete assertions in `crates/tools/tests/bash.rs`.
  - `kill_task` moves from `MutationLockKey::Exclusive` to `MutationLockKey::None` in `crates/shell/src/session/tool_calls.rs`.
  - Every `SessionHandle` method awaiting a `oneshot` or `ShutdownGate` receipt enforces a default timeout (`DEFAULT_HANDLE_RECEIPT_TIMEOUT = 5s` for control/query roundtrips, `DEFAULT_HANDLE_CLEANUP_TIMEOUT = 15s` for `kill_task_from_ui` / `delete` / `shutdown_with_report`, overridable on `SessionHandle` for fast tests) and returns an explicit timeout error when the peer neither replies nor drops the channel.
- **Two-phase milestone discipline:** Complete and pass the Task 10 Phase 1 verification gate before starting Task 11. Never claim Phase 2 features are complete after Phase 1, and never claim the spec is complete before Task 13 passes.
- **Test & safety hygiene:** Use channels, `Barrier`, `Notify`, and short controllable timeouts rather than long sleeps; always kill spawned sleep children in teardown; enforce `0o700` dir / `0o600` file permissions and `O_NOFOLLOW` symlink safety on sidecar logs; never swallow I/O or lock errors silently.

---

## Review Focus

High-risk failure modes explicitly pinned to tasks and tests:

1. **Darwin/Linux PGID zombie anchor & `std::process::Child` ownership (Tasks 2, 4, 10):** Replace `tokio::process::Command::kill_on_drop(true)` in `bash.rs` with `std::process::Command` wrapped in `ChildOwnershipGuard` + non-blocking pipe adapters (`OwnedFd` / `tokio::net::unix::pipe`), retry `waitid(P_PID, pid, WEXITED | WNOWAIT)` on `EINTR`, and parse Linux `/proc/<pid>/stat` safely via `rfind(')')` after command name. On macOS XNU, `kill(-pgid, 0)` returns `EPERM` (not `ESRCH`) once all remaining members are zombies/exiting, transitioning to `ESRCH` only after final `child.wait()`. Natural exit (`exit 0` with `sleep 600 >/dev/null 2>&1 &`) must also clean `-pgid` descendants before releasing slots or emitting `TaskCompleted`.
2. **Fast-command `TaskStarted < TaskCompleted` & `ToolOutputDelta` ordering (Tasks 2, 4, 6, 10):** A command finishing before `bash` returns `ToolRunResult` must still commit `TaskStarted` before `TaskCompleted`, commit terminal status once, and drain all `ToolOutputDelta` frames via a `ToolContext` pump slot transferred at task registration time (before releasing the waiter).
3. **Single terminal convergence, `Draining` stop arbitration & non-blocking drain (Tasks 2, 3, 4, 8, 10):** Natural exit captures provisional exit reason upon `Starting/Running -> Draining`. An active `Draining` wait interrupted by `TimedOut` or stop commits `TimedOut`/`StoppedByUser`/`StoppedByModel` (`KillOutcome::Killed`); once drain completes naturally and converges `Terminal`, late `kill_task` returns `KillOutcome::AlreadyExited` without overwriting natural outcome. Log writer enqueue from pipe pumps MUST use non-blocking `try_send` so slow disks degrade cleanly (`LogAvailability::Incomplete`) without stalling `2000ms` / `200ms` drain windows; `SessionClosed` tears down all tasks concurrently under `SHUTDOWN_BUDGET`.
4. **`BashArgs` single-knob `block_until_ms` & `DEFAULT_BACKGROUND_MAX_RUNTIME = 10h` backstop (Tasks 4, 10, 11):** Remove `background` and `is_background` from `BashArgs` so `block_until_ms` (`0` = immediate background, `> 0` = wait then background) is the single backgrounding knob. Enforce `DEFAULT_BACKGROUND_MAX_RUNTIME = Duration::from_secs(36_000)` (`10h`, overridable via `BashTool.background_max_runtime` for tests) on all background tasks without an explicit positive `timeout` (`block_until_ms = 0`, `block_until_ms > 0` handoff, and `Ctrl+B` transfer) so deadlocked tasks expire with `TerminationReason::TimedOut`, release their active slot out of `32`, and notify the model.
5. **No fake `ConversationItem::User`, workspace exhaustive matches, stable `DeliveryProof` & `Option<u64>` safety (Tasks 1, 5, 7, 8, 9, 10):** Keep `BackgroundTaskNotice` distinct from `User`, handle every exhaustive `ConversationItem` match (`sampler/budget.rs`, `chat/usage.rs`, `chat/actor.rs` 5 notice helpers, `chat/persist.rs::repair_unfinished_tool_calls`, `shell/session/compact.rs`, `tui/transcript.rs`), preserve `PromptQueueState` alignment during `BackgroundWakeStarted`, identify kept-branch proofs via surviving `notice_seq` / `tool_call_id` membership in post-rewind `new_items` (never bare `live item_index` which shifts under `rewind_history`/compaction), and explicitly pattern-match `started_turn_prompt_index` (`None => discard`, NEVER `Option::cmp` where `None < Some(_)`!).
6. **`CheckpointTaint::BackgroundTask` advisory behavior & `256` cap under `/rewind` (Tasks 5, 8, 9, 10):** `prepare_rewind_transaction` only blocks on blocking taints (`Subagent`, etc.); `BackgroundTask` warns in confirm/report without blocking history rewind. Kept-branch tasks reset from `Delivered -> Pending` during `/rewind` may temporarily hold unconsumed count `>= 256` without failing `/rewind`, blocking only new background admissions until `< 256`. `MAX_COMPLETED_TASKS = 64` memory pruning only evicts `Terminal + (Delivered | DiscardedBranch) + active_waiters == 0`.
7. **All-shutdown quiesce, sidecar-first deletion & `/new`/`/resume`/`/clear` await (Tasks 3, 5, 6, 8, 9, 10):** Every session shutdown path (root & child subagent, close & delete) stops admissions, tears down tasks concurrently, and awaits `TaskLogStore::quiesce_for_delete()` cleanly so parent `remove_subagent_tree` never races child log writers. `/new`, `/resume`, `/clear` in `session_ops.rs` await bounded cleanup rather than firing-and-forgetting `Shutdown` (updating `settings_replaced_session_inherits_threshold` in `session_ui/mod.rs` so its mock handle does not hold an unpolled `_cmd_rx` open!). `remove_session_artifacts` deletes `.tasks/` BEFORE `.meta.json` and `.jsonl`.
8. **Backward-compatible shutdown, `SessionHandle` default receipt timeouts & child session bounds (Tasks 6, 8, 9, 10, 11):** Keep `SessionHandle::shutdown() -> Result<(), String>` unchanged for 30+ callers; unify `ShutdownGate` (`handle.rs`) and `SessionActor` final shutdown result around `Result<ShutdownCleanupReport, String>` so `shutdown()` is a thin wrapper over `shutdown_with_report()` and concurrent callers share the same report (updating all 15 exhaustive `SessionCommand` mocks in `session_ui_tests.rs`). Wrap every `oneshot` and `ShutdownGate` receipt wait in `SessionHandle` (`crates/shell/src/session/handle.rs`) in a bounded timeout (`DEFAULT_HANDLE_RECEIPT_TIMEOUT = 5s`, `DEFAULT_HANDLE_CLEANUP_TIMEOUT = 15s`, overridable via `with_receipt_timeout` / `set_receipt_timeout` for fast tests) so an unresponsive or mock actor that neither replies nor drops the channel fails loudly with a clear timeout error instead of hanging forever. `headless.rs` always awaits `handle.shutdown_with_report().await` even if `shutdown_subagents().await` returns an error; `cleanup_unconfirmed` logs affected task IDs to `stderr` and turns exit code `0` into `1`. Child sessions (`finish_child_session`) default `background_task_auto_wake = false` (and count any enabled synthetic wake toward `max_turns`).
9. **Phase 2 `Ctrl+B` strict gate, `call_id` plumbing & modal key safety (Tasks 11, 12, 13):** Propagate `call_id` cleanly in **BOTH** production `crates/shell/src/session/tool_calls.rs::execute_prepared` (`.with_call_id(call_id.clone())` before `ToolSnapshot::call`, because production never calls `ToolBridge::call`!) AND `ToolBridge::call` (for direct tests), guard foreground registration with an RAII cleanup drop guard, build `/tasks` on `ModalWindowState` without typing-to-search character interception so `x`/`s`/`Delete` stop and `j`/`k` vim nav have zero conflict, and intercept exact `CONTROL` `Ctrl+B` inside `composer_keys.rs::handle_input_key` BEFORE `apply_readline_key` (never `Ctrl+Alt+B`, and never while `subagent_view` or modals are active).

---

## File Map

| Layer | Action | File | Responsibility |
| --- | --- | --- | --- |
| Protocol | Modify | `crates/protocol/src/conversation.rs`, `crates/protocol/src/lib.rs` | `BackgroundTaskNotice*` structs/enums (`StoppedByUser`/`StoppedByModel`) & `ConversationItem::BackgroundTaskNotice` |
| Protocol | Modify | `crates/protocol/src/conversation/notice.rs`, `messages.rs`, `responses.rs`, `chat_completions.rs`, `notice_encode_tests.rs` | Notice wire fragments, `normalize_subagent_notices` delay ordering, provider encoding tests |
| Sampler | Modify | `crates/sampler/src/budget.rs` | Handle `ConversationItem::BackgroundTaskNotice` in budget sizing |
| Tools | Create | `crates/tools/src/process_group.rs` | Cross-platform `std::process::Child` `waitid(WNOWAIT)` (`EINTR` retry) zombie anchor, `-pgid` kill & Darwin `EPERM`/Linux `/proc` verification, `ChildOwnershipGuard` |
| Tools | Create | `crates/tools/src/task_logs.rs` | Session private `.tasks/` sidecar, non-blocking bounded async writer + `quiesce_for_delete`, atomic 64/256 MiB quotas, oldest-delivered eviction, UTF-8 safe 64 KiB pagination, restart recovery |
| Tools | Modify | `crates/tools/Cargo.toml`, `crates/tools/src/tasks.rs`, `crates/tools/src/lib.rs` | Enable Tokio `"net"` feature in `tools` for non-blocking pipe reads; `TaskPhase`, `TerminationReason`, single convergence commit, active `Draining` stop arbitration, capacity `32`/`256`, filtered `64`-item pruning, `TaskEventSink`, concurrent `ShutdownCleanupReport` |
| Tools | Modify | `crates/tools/src/tool.rs`, `crates/tools/src/implementations/bash.rs`, `task_output.rs`, `kill_task.rs`, `tests/bash.rs` | `ToolContext` `call_id` + pump handoff, `std::process::Command` + `ChildOwnershipGuard`, 4-field `BashArgs` (`block_until_ms` without `background`/`is_background`), `DEFAULT_BACKGROUND_MAX_RUNTIME = 10h` (`background_max_runtime` on `BashTool`), `2000ms`/`200ms` drain, paginated `TaskOutputArgs`, unified `KillOutcome` |
| Tools (Ph 2) | Modify | `crates/tools/src/bridge.rs`, `crates/tools/src/implementations/bash.rs` | Forward `call_id` in `ToolBridge::call`, call-scoped atomic `BashRegistry` transfer state machine (applying `background_max_runtime` when no explicit `timeout`), RAII foreground guard & `private_state_file` ownership handoff |
| Chat | Modify | `crates/chat/src/usage.rs`, `commands.rs`, `handle.rs`, `actor.rs` | Complete `BackgroundTaskNotice` handling in `usage.rs` (all match sites), `actor.rs` (`max_notice_seq`, `uncovered_notice_tokens`, `anchor_matches`, `live_matches_snapshot`, `merge_compact_candidate`), `NoticeBook`, `AppendBackgroundTaskNotice` |
| Chat | Modify | `crates/chat/src/compact.rs`, `rewind.rs`, `rewind_txn.rs`, `persist.rs`, `subagent_notice_tests.rs` | Compaction/rewind retention, `repair_unfinished_tool_calls`, `CheckpointTaint::BackgroundTask::is_blocking() == false`, sidecar-first deletion in `remove_session_artifacts` |
| Agent | Modify | `crates/agent/templates/prompt.md` | Document `block_until_ms` (`0` or positive wait), 10h background max runtime cap & workspace concurrency warning |
| Shell | Create | `crates/shell/src/session/tasks.rs` | `SessionActor` single delivery coordinator (`Pending -> Reserved -> Delivered | DiscardedBranch`), stable ID/sequence `DeliveryProof`, batch builder with overflow retention, explicit `Option<u64>` branch attribution & `/rewind` proof resets |
| Shell | Modify | `crates/shell/src/session/events.rs`, `mod.rs`, `spawn.rs`, `host.rs`, `lib.rs` | `SessionEvent::{TaskStarted, TaskCompleted, BackgroundWakeStarted}`, `ShutdownCleanupReport`, log store, event sink & child session defaults (`auto_wake=false`, `max_turns` accounting) |
| Shell | Modify | `crates/shell/src/session/tool_calls.rs`, `commands.rs`, `actor.rs`, `turn.rs`, `handle.rs` | Pre-armed pump ownership, `kill_task -> MutationLockKey::None`, `CheckpointTaint::BackgroundTask`, tool-result commit dedup, synthetic wake (`PromptQueueState` synced), rewind/compact select sync, unified `ShutdownGate` compat `shutdown()` + `shutdown_with_report()` + quiesce on all shutdown paths + default receipt timeouts across all `SessionHandle` `oneshot`/`ShutdownGate` awaits |
| Shell | Modify | `crates/shell/src/session/rewind_cmd.rs`, `rewind_state.rs`, `compact.rs` | `/rewind` branch discard/reset using surviving `new_items` membership + `RewindReport.taints`, prioritized `format_runtime_compaction_reminder`, all `SubagentNotice` paths in `compact.rs` |
| Shell (Ph 2) | Modify | `crates/shell/src/session/commands.rs`, `handle.rs`, `actor.rs`, `tool_calls.rs` | Inject `with_call_id` into `execute_prepared` before `ToolSnapshot::call`; add `ListTaskRecords`, `ReadTaskLogPage`, `KillSessionTask`, `BackgroundActiveBash` commands & handle APIs |
| Shell Tests | Create | `crates/shell/tests/background_tasks.rs` | Phase 1 end-to-end integration tests covering Spec §12 items 1–9 |
| Tandrio | Modify | `crates/tandrio/src/config.rs`, `cli.rs`, `lib.rs`, `headless.rs` | `background_task_auto_wake` & log quota config, headless `-p` unconditional `shutdown_with_report()` await + stderr diagnostic + exit `0 -> 1` |
| Tandrio | Modify | `crates/tandrio/src/ui/session_view.rs`, `session_ui/{commands,event_loop,mod,overlay_build,restore,runtime,session_ops}.rs`, `session_ui_tests.rs`, `tui/{transcript,scrollback,render}.rs` | `/new`/`/resume`/`/clear` awaited shutdown in `session_ops.rs`, 15 `SessionCommand` mock loops & `settings_replaced_session_inherits_threshold` fix, idempotent completion lines, `BackgroundWakeStarted` + `PromptQueueState` handling, `/rewind` advisory warning & report, `TranscriptEntry::BackgroundTaskNotice`, `tests/headless.rs` |
| Tandrio (Ph 2) | Create/Modify | `crates/tandrio/src/tui/overlays/tasks.rs`, `overlays/mod.rs`, `tui/slash.rs`, `ui/{overlay,input_event}.rs`, `tui/app/{overlay_commands,composer_keys,chrome,input,session_view}.rs`, `session_ui/{commands,input,event_loop,overlay_build,runtime}.rs`, `crates/tandrio/src/session_ui_tests.rs`, `crates/shell/tests/background_tasks.rs`, `crates/tandrio/src/tui/app/tests/` | `/tasks` `ModalWindowState` panel & paginated viewer & `x`/`s`/`Delete` stop (no search-typing / `j`/`k` conflict), `Ctrl+B` 7-condition gate in `handle_input_key` with exact `CONTROL` check & conditional hint, Phase 2 mock updates & tests |

---

## Phase 1: Lifecycle Reliability

### Task 1: Protocol — `BackgroundTaskNotice` Variant, Wire Encoding, Reordering & Workspace Exhaustive Match Compile Bridge

**Files:**
- Modify: `crates/protocol/src/conversation.rs`
- Modify: `crates/protocol/src/lib.rs`
- Modify: `crates/protocol/src/conversation/notice.rs`
- Modify: `crates/protocol/src/conversation/messages.rs`
- Modify: `crates/protocol/src/conversation/responses.rs`
- Modify: `crates/protocol/src/conversation/chat_completions.rs`
- Modify: `crates/protocol/src/conversation/notice_encode_tests.rs`
- Modify: `crates/sampler/src/budget.rs`
- Modify: `crates/chat/src/usage.rs` (exhaustive match arm in `estimate_items_tokens`, full logic completed in Task 5)
- Modify: `crates/tandrio/src/tui/transcript.rs` (temporary ignore/placeholder arm in `TranscriptState` restore match, full rendering completed in Task 9)

**Interfaces:**
- *Consumes:* `ConversationItem::SubagentNotice`, `normalize_subagent_notices`, `tool_group_end`, `is_prefix_token`.
- *Produces:* `BackgroundTaskNoticeStatus` (`StoppedByUser` and `StoppedByModel` kept distinct), `BackgroundTaskNoticeEntry`, `BackgroundTaskNoticeItem`, `BackgroundTaskNoticeDraft`, `BackgroundTaskNoticeReceipt`, `ConversationItem::BackgroundTaskNotice(BackgroundTaskNoticeItem)`, `background_task_notice_fragment(&BackgroundTaskNoticeItem) -> String`, unified reordering of both `SubagentNotice` and `BackgroundTaskNotice` inside `normalize_subagent_notices`, and workspace-clean exhaustive `ConversationItem` arms across `sampler`, `chat`, and `tandrio`.

- [ ] **Step 1: Write failing protocol tests**
  In `crates/protocol/src/conversation/notice_encode_tests.rs`:
  - Add `background_task_notice_is_not_encoded_as_bare_user_and_preserves_batch_fields`: construct `ConversationItem::BackgroundTaskNotice(...)` with `notice_seq`, 3 entries (`TimedOut`, `StoppedByUser`, and `StoppedByModel`), and `remaining_pending: 3`; assert JSON serialization tag uses `"background_task_notice"` (not `"user"`), and assert Messages, Responses, and Chat Completions encoders emit a synthetic notice fragment containing all task IDs, distinct termination statuses (explicitly stating `stopped by user; do not restart` for `StoppedByUser`), output-note guidance (`get_task_output`), cleanup diagnostic when `cleanup_unconfirmed: true`, and overflow hint (`remaining_pending: 3`) without leaking internal struct names.
  - Add `normalize_subagent_notices_delays_background_task_notice_across_tool_group`: verify a `BackgroundTaskNotice` interleaved between `Assistant(tool_calls)` and its matching `ToolResult` items is moved after `tool_group_end`, preserving valid tool pairing across all 3 provider adapters.

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol notice --offline
  ```
  Expected: compile error (`BackgroundTaskNotice` / types do not exist yet).

- [ ] **Step 3: Implement `BackgroundTaskNotice` types, reordering, provider encodings & workspace exhaustive matches**
  1. In `crates/protocol/src/conversation.rs` & `lib.rs`:
     - Add `#[serde(rename_all = "snake_case")] pub enum BackgroundTaskNoticeStatus { Completed, Failed, TimedOut, StoppedByUser, StoppedByModel, SessionClosed, InterruptedOnRestart, Unknown }`.
     - Add `BackgroundTaskNoticeEntry { pub task_id: String, pub status: BackgroundTaskNoticeStatus, #[serde(default, skip_serializing_if = "Option::is_none")] pub exit_code: Option<i32>, #[serde(default, skip_serializing_if = "Option::is_none")] pub signal: Option<i32>, #[serde(default, skip_serializing_if = "Option::is_none")] pub duration_ms: Option<u64>, pub label: String, #[serde(default, skip_serializing_if = "Option::is_none")] pub output_note: Option<String>, #[serde(default)] pub cleanup_unconfirmed: bool }`.
     - Add `BackgroundTaskNoticeItem { pub notice_seq: u64, pub delivery_id: String, pub entries: Vec<BackgroundTaskNoticeEntry>, #[serde(default)] pub remaining_pending: usize, pub summary: String }`.
     - Add `BackgroundTaskNoticeDraft { pub delivery_id: String, pub entries: Vec<BackgroundTaskNoticeEntry>, pub remaining_pending: usize, pub summary: String }` and `BackgroundTaskNoticeReceipt { pub notice_seq: u64 }`.
     - Add `ConversationItem::BackgroundTaskNotice(BackgroundTaskNoticeItem)` (`#[serde(rename = "background_task_notice")]` under existing serde tagging) plus helper methods `pub fn notice_seq(&self) -> Option<u64>` / `pub fn is_notice(&self) -> bool` where clean.
     - Do NOT map `ConversationItem::BackgroundTaskNotice` to `ConversationItem::User` anywhere.
  2. In `crates/protocol/src/conversation/notice.rs`:
     - Add `pub fn background_task_notice_fragment(notice: &BackgroundTaskNoticeItem) -> String` formatting structured task rows (`task_id`, distinct status string including explicit `"stopped by user; do not automatically restart"` for `StoppedByUser`, duration, optional `output_note` referencing `get_task_output`, `cleanup_unconfirmed` diagnostic, and `remaining_pending` overflow note if `> 0`) from `notice.entries` / `notice.summary`.
     - Update `is_prefix_token`, `any` predicate in `normalize_subagent_notices`, and notice collection loop in `delay_notices` to treat `ConversationItem::BackgroundTaskNotice(_)` identically to `ConversationItem::SubagentNotice(_)`.
  3. In `crates/protocol/src/conversation/{messages,responses,chat_completions}.rs`:
     - Handle `ConversationItem::BackgroundTaskNotice(notice)` via `background_task_notice_fragment(notice)` alongside the existing `ConversationItem::SubagentNotice(notice)` branch in each backend serializer/adapter.
  4. Keep downstream workspace crates compiling at Task 1 commit:
     - In `crates/sampler/src/budget.rs` (line ~152 exhaustive `ConversationItem` match): add `ConversationItem::BackgroundTaskNotice(item) => self.add_text(&protocol::background_task_notice_fragment(item)),` so token budget estimation matches the exact wire fragment encoded for providers.
     - In `crates/chat/src/usage.rs` (line ~179 exhaustive `estimate_items_tokens` match): add `ConversationItem::BackgroundTaskNotice(notice) => bytes += protocol::background_task_notice_fragment(notice).len().max(notice.summary.len()),`.
     - In `crates/tandrio/src/tui/transcript.rs` (line ~861 exhaustive `ConversationItem` match): add `| ConversationItem::BackgroundTaskNotice(_) => {}` as a temporary pass-through until Task 9 implements `TranscriptEntry::BackgroundTaskNotice`.

- [ ] **Step 4: Run protocol tests and full workspace compile check to verify pass**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: `protocol` and `sampler` pass, and the entire workspace (including all tests) compiles with zero missing enum-match errors.

- [ ] **Step 5: Commit Task 1**
  ```bash
  git add crates/protocol crates/sampler crates/chat/src/usage.rs crates/tandrio/src/tui/transcript.rs
  git commit -m "protocol: add BackgroundTaskNotice item, tool-group normalization, and workspace match arms"
  ```

---

### Task 2: Tools — Un-reaped PGID Ownership Anchor & Unified Task Lifecycle State Machine

**Files:**
- Modify: `crates/tools/Cargo.toml` (enable `tokio` `"net"` feature in `[dependencies]` for `tokio::net::unix::pipe`; root `Cargo.toml` omits `"net"` and `shell`/`mcp` only enable it in `[dev-dependencies]`)
- Create: `crates/tools/src/process_group.rs`
- Modify: `crates/tools/src/tasks.rs`
- Modify: `crates/tools/src/lib.rs`
- Modify: `crates/tools/src/implementations/bash.rs` (migrate `BackgroundTask` struct literal at line 557 to helper so `tools` compiles cleanly)
- Modify: `crates/shell/src/session/compact.rs` (migrate `BackgroundTask` literal to helper)
- Modify: `crates/tandrio/src/tui/app/tests/rail.rs` (migrate `BackgroundTask` literal to helper)

**Interfaces:**
- *Consumes:* `libc`, `std::process::Child`, `std::process::Command` (`os::unix::process::CommandExt`), `tokio::net::unix::pipe`, existing `TaskStatus`, `KillOutcome`, `RunningTaskSnapshot { pub id: String, pub command: String }`, `TaskSnapshot`.
- *Produces:*
  - `process_group::{ChildOwnershipGuard, LeaderExit, PgidCleanupOutcome, wait_leader_unreaped, terminate_controlled_pgid, reap_leader, spawn_pgid_leader_with_pipes}`
  - `tasks::{TaskPhase, StopOrigin, TerminationReason, LogAvailability, OutputDrainState, TaskReservation, TaskRecordSnapshot, TaskStartEvent, TaskCompleteEvent, TaskEventSink, ShutdownCleanupReport, MAX_ACTIVE_TASKS /* 32 */, MAX_UNDELIVERED_TASKS /* 256 */, MAX_COMPLETED_TASKS /* 64 */, SIGTERM_GRACE /* 200ms */, DEFAULT_PIPE_DRAIN /* 2000ms */, STOP_POST_KILL_DRAIN /* 200ms */, SHUTDOWN_BUDGET}`
  - `TaskRegistry::reserve_capacity`, `TaskRegistry::register_reserved`, `TaskRegistry::transition_to_draining`, `TaskRegistry::commit_terminal`, `TaskRegistry::kill_with_origin`, `TaskRegistry::shutdown_all_bounded`.

- [ ] **Step 1: Write failing PGID anchor & state-machine unit tests**
  In `crates/tools/src/process_group.rs` (`#[cfg(test)] mod tests`) and `crates/tools/src/tasks.rs`:
  - `leader_exit_with_live_descendant_keeps_pgid_anchored_until_descendant_killed`: spawn a session-group leader `sh -c 'sleep 600 >/dev/null 2>&1 & exit 0'` via `std::process::Command`; obtain child PID (`== pgid`); await `wait_leader_unreaped`; assert leader zombie still exists (`reap_leader` not called yet), assert `terminate_controlled_pgid` kills the `sleep 600` descendant BEFORE reaping leader, confirm `cleanup_unconfirmed == false`, then call `reap_leader` and verify `kill(-pgid, 0) == ESRCH`.
  - `lost_leader_ownership_marks_cleanup_unconfirmed_without_signaling_pgid`: inject simulated `ECHILD` ownership loss before termination and assert `terminate_controlled_pgid` does NOT issue `kill(-pgid, ...)` and returns `cleanup_unconfirmed: true`.
  - `single_convergence_natural_exit_and_draining_stop_arbitration`:
    - When natural exit completes drain and commits `Exited(0)` before stop takes effect, `kill_with_origin(StopOrigin::Model)` returns `KillOutcome::AlreadyExited` and does NOT overwrite `Exited(0)`.
    - When main shell exits into active `Draining` (e.g. descendant still holding pipe) and `kill_with_origin(StopOrigin::User)` cancels the drain before completion, `UserStopped` commits once and returns `KillOutcome::Killed` cleanly.
  - `capacity_32_active_and_256_undelivered_and_pruning_preserves_pending`: test active cap `32`, undelivered cap `256` (covering reservation + pending + reserved), release on `ForegroundCompleted` / `StartFailed`, and assert inserting `100` `Terminal` tasks NEVER evicts tasks whose `needs_model_delivery == true` or `active_waiters > 0` past `MAX_COMPLETED_TASKS = 64`.
  - `task_started_always_emits_before_task_completed_and_concurrent_shutdown_is_bounded`: test that even when waiter completion immediately follows registration, `TaskEventSink` observes `Started(id)` strictly before `Completed(id)`; spawn 10 trapped-SIGTERM tasks and assert `shutdown_all_bounded` finishes concurrently well under `SHUTDOWN_BUDGET` (`< 3s`, not `10 * 2s`).

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools process_group --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools tasks --offline
  ```
  Expected: compile errors for missing module and symbols.

- [ ] **Step 3: Implement `Cargo.toml` Tokio feature, `process_group.rs`, and upgrade `tasks.rs`**
  0. In `crates/tools/Cargo.toml`: enable Tokio `"net"` feature (`tokio = { workspace = true, features = ["net"] }`) so `tokio::net::unix::pipe::Receiver::from_owned_fd` (and `AsyncFd`) compiles when building or testing `tools` standalone (`--offline` remains untouched since `mio` is already active in `Cargo.lock` via `"process"`).
  1. Implement `crates/tools/src/process_group.rs`:
     - `spawn_pgid_leader_with_pipes`: spawn via `std::process::Command` (with `process_group(0)` and `Stdio::piped()` — replacing `tokio::process::Command::kill_on_drop(true)` so Tokio's background reaper never steals ownership or only kills the leader PID), extract raw `OwnedFd` stdout/stderr pipes converted cleanly via `tokio::net::unix::pipe::Receiver::from_owned_fd` (wrapped for non-blocking async reads), and store the raw `std::process::Child` inside `ChildOwnershipGuard`.
     - `ChildOwnershipGuard`: wraps `Option<std::process::Child>` + `leader_pid: i32` + `pgid: i32` + `ownership_valid: bool`. `Drop` kills `-pgid` only if `ownership_valid && !reaped`, then calls `child.wait()` cleanly to prevent orphan zombies on task abort/panic.
     - `wait_leader_unreaped`: runs `libc::waitid(libc::P_PID, pid as id_t, &mut siginfo, libc::WEXITED | libc::WNOWAIT)` in `spawn_blocking`, **retrying in a loop whenever `errno == libc::EINTR`**, alongside a cancellable interrupt notifier (`stop_rx` via `tokio::select!`) — critically, while `waitid` blocks, do NOT drop or reap `Child` when `stop_rx` triggers! Instead, the async controller checks `guard.ownership_valid()`, sends `libc::kill(-pgid, libc::SIGTERM)`, waits `SIGTERM_GRACE` (`200ms`) racing against `waitid` completion, then escalates to `libc::kill(-pgid, libc::SIGKILL)`, so `waitid` wakes up WITHOUT having reaped the leader. If `waitid` returns `ECHILD`, mark `ownership_valid = false` (`LeaderExit::OwnershipLost`).
     - `terminate_controlled_pgid(guard, grace_already_elapsed)`: if `!guard.ownership_valid()`, return `PgidCleanupOutcome { cleanup_unconfirmed: true, ... }` without signaling `-pgid`. Otherwise probe `libc::kill(-pgid, 0)`:
       - Note macOS vs Linux kernel invariant: while only the un-reaped zombie leader occupies `-pgid`, `kill(-pgid, 0)` returns `EPERM` on macOS XNU (and `0` on live non-leader descendants). Probe helper `pgid_has_live_members(pgid, leader_pid)`: returns `Ok(false)` on `ESRCH`, or on `#[cfg(any(target_os = "macos", target_os = "freebsd"))]` `EPERM` while leader zombie is anchored, or on `#[cfg(target_os = "linux")]` inspects `/proc/<pid>/stat` by scanning backward with `stat_line.rfind(')')` (handling spaces/parens in `comm`) to check whether any member with matching `pgrp == pgid` and `pid != leader_pid` is non-zombie (`state != 'Z' && state != 'X'`).
       - If live members remain (or probe uncertain): send `SIGTERM` -> bounded sleep/poll `200ms` -> if still live, send `SIGKILL` -> bounded short poll (`200ms`) for live members clearing; if live members STILL remain (or ownership fails), record `cleanup_unconfirmed = true`.
       - ONLY AFTER descendant termination/verification completes, call `reap_leader(&mut guard)` (`waitid` without `WNOWAIT` / `child.wait()`) and assert final post-reap `kill(-pgid, 0) == ESRCH`.
  2. Upgrade `crates/tools/src/tasks.rs` (and re-export in `lib.rs`):
     - Define `TaskPhase { Starting, Running, Draining, Terminal }`, `StopOrigin { Model, User }`, `TerminationReason { Exited(i32), Signaled(i32), TimedOut, UserStopped, ModelStopped, SessionClosed, InterruptedOnRestart, WaitError(String), Unknown }`, `LogAvailability { Available, Unavailable, Incomplete(String), Evicted }`, `OutputDrainState { Complete, Incomplete }`.
     - Retain `RunningTaskSnapshot { pub id: String, pub command: String }` for existing rail callers; add `TaskRecordSnapshot` containing full Phase 1/2 metadata (`id`, `tool_call_id`, `owner_session_id`, `command`, `description`, `cwd`, `started_at_ms`, `finished_at_ms`, `phase`, `termination`, `cleanup_unconfirmed`, `output_drain_incomplete`, `log_availability`, `output_bytes`, `tail_preview`).
     - Replace `take_for_kill` eager `TaskStatus::Killed` mutation with unified intent + convergence:
       - `transition_to_draining(id, candidate_natural_exit)` captures provisional natural outcome upon main shell exit while pipe drain & PGID cleanup proceed (still cancellable by active-drain `TimedOut` or `KillTarget` until convergence).
       - `KillTarget` checks state: if already `Terminal`, return immediately (`AlreadyExited`); otherwise register `stop_intent: Some((origin, notify))`, wake `stop_notify` on the live waiter/active drain, and watch `terminal_watch: watch::Receiver<Option<TaskRecordSnapshot>>`.
       - The waiter/monitor has ONE private helper `converge_terminal(&self, id, resolution)`: atomically moves `phase -> Terminal`, writes final `TerminationReason` ONCE, updates `TaskStatus` compatibility field (`Exited` / `Signaled` / `Killed` for `UserStopped|ModelStopped|TimedOut|SessionClosed`), attaches terminal log status, releases `active` slot (and `undelivered` slot if canceled before registration / failed / discarded), removes finished `waiter` handle safely, notifies `terminal_watch` / `notify`, and emits `TaskCompleteEvent` via `TaskEventSink`.
       - `kill_with_origin(id, origin)` awaits `terminal_watch` up to bounded grace + escalation + `REAP_TIMEOUT` and inspects the converged `TerminationReason`: returns `KillOutcome::Killed` iff committed reason matches `UserStopped | ModelStopped | SessionClosed | TimedOut` stopped by this cancellation (including an active `Draining` interrupted by stop), or `KillOutcome::AlreadyExited` if natural `Exited`/`Signaled` finished draining and committed `Terminal` first!
     - Provide `TaskRegistry::for_test_record(...)` / `insert_test_task(...)` helper and update all 3 `BackgroundTask` literal sites in `crates/tools/src/implementations/bash.rs`, `crates/shell/src/session/compact.rs`, and `crates/tandrio/src/tui/app/tests/rail.rs` cleanly.
     - Implement serialized `TaskEventSink`: wrap registration + `emit(TaskStartEvent)` inside the registry mutex/sequential sender channel so `TaskStarted(id)` is ALWAYS queued ahead of `TaskCompleted(id)`.
     - Implement `shutdown_all_bounded(budget: Duration) -> ShutdownCleanupReport { pub cleanup_unconfirmed_task_ids: Vec<String>, pub timed_out: bool }` signaling all non-terminal tasks concurrently and joining them under one `tokio::time::timeout(budget, futures_join_all)`.
     - Restrict `prune_completed` to only evict tasks with `phase == Terminal && !holds_undelivered_slot && active_waiters == 0`.

- [ ] **Step 4: Run tests to verify pass**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: `tools` compiles & passes, and all 3 `BackgroundTask` literal sites across `tools`/`shell`/`tandrio` compile cleanly.

- [ ] **Step 5: Commit Task 2**
  ```bash
  git add crates/tools crates/shell/src/session/compact.rs crates/tandrio/src/tui/app/tests/rail.rs
  git commit -m "tools: add un-reaped PGID anchor and unified task convergence state machine"
  ```

---

### Task 3: Tools — Private Sidecar Log Store, Bounded Writer Quiesce, Quotas, Eviction & Pagination

**Files:**
- Create: `crates/tools/src/task_logs.rs`
- Modify: `crates/tools/src/lib.rs`
- Modify: `crates/tools/src/tasks.rs`

**Interfaces:**
- *Consumes:* `tokio::fs`, `tokio::io`, `tokio::sync`, `tasks::{TaskRegistry, TaskRecordSnapshot, LogAvailability, TerminationReason}`.
- *Produces:*
  - Sidecar helpers: `task_dir_for(session_path: &Path) -> PathBuf` (`<session_path>.tasks`), `tasks_meta_path_for(session_path: &Path) -> PathBuf` (`tasks.meta.json` inside `.tasks/`), `remove_task_sidecar_dir(session_path: &Path) -> io::Result<()>`
  - `TaskLogConfig { pub task_limit_bytes: u64 /* 64 MiB */, pub session_limit_bytes: u64 /* 256 MiB */, pub writer_queue_capacity: usize }`
  - `TaskLogPage { pub task_id: String, pub offset: u64, pub next_offset: u64, pub total_log_bytes: u64, pub total_stream_bytes: u64, pub content: String, pub eof: bool, pub completed: bool, pub log_availability: LogAvailability, pub integrity_note: Option<String> }`
  - `TaskLogStore`: per-session manager with atomic quota reservation, bounded background file-writer channel + `quiesce_for_delete(&self)`, oldest-delivered eviction (`evict_delivered_log`), UTF-8-safe up to `64 KiB` `read_log_page(task_id, offset, max_bytes)`, persisted `tasks.meta.json`, and `recover_persisted_tasks(session_path)` marking non-terminal entries `TerminationReason::InterruptedOnRestart`.

- [ ] **Step 1: Write failing `task_logs.rs` unit tests**
  In `crates/tools/src/task_logs.rs`:
  - `enforces_private_permissions_and_rejects_symlinks`: verify sidecar dir `0o700`, log/meta files `0o600`, and symlinked log target is rejected without following (`O_NOFOLLOW`).
  - `atomic_per_task_64mib_and_session_256mib_quotas_reserve_prefix_cleanly`: test two concurrent writers competing near the configurable session cap (small test override e.g. `4096` / `8192` bytes, defaults `64 MiB` / `256 MiB`); assert combined written bytes never exceed `session_limit_bytes`, exceeding task marks `truncated_limit: true` (`LogAvailability::Incomplete` / `truncated=limit`) without killing process, and reads return exact continuous prefix.
  - `oldest_delivered_eviction_and_slow_disk_backpressure_degrade_safely`: assert evicting oldest delivered task logs marks them `LogAvailability::Evicted` (`log_evicted`) instead of empty complete logs; assert blocking/failing writer stops further disk appends after queue limit and sets `LogAvailability::Incomplete(...)` (`log_incomplete`) without deadlocking pipe drains.
  - `read_log_page_handles_multibyte_utf8_boundaries_and_64kib_cap`: write multi-byte UTF-8 spanning page boundary and > `64 KiB` output; assert `read_log_page` advances clean UTF-8 boundaries with exact `next_offset` (`<= 64 KiB`), and `session_a` cannot read `session_b`'s task ID.
  - `quiesce_for_delete_drains_writer_and_restart_marks_interrupted`: verify `quiesce_for_delete` flushes pending writes and drops file handles cleanly BEFORE deletion; verify reloading `tasks.meta.json` where task was `Running`/`Draining` promotes it to `TerminationReason::InterruptedOnRestart` and leaves existing log bytes readable without signaling old PIDs.

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools task_logs --offline
  ```
  Expected: compile error.

- [ ] **Step 3: Implement `crates/tools/src/task_logs.rs` & wire into `tasks.rs` / `lib.rs`**
  1. Create `crates/tools/src/task_logs.rs`:
     - Sidecar path derivation `<session_file>.tasks/` (mirroring `.changes` / `.images` sibling sidecars), enforcing `0o700` dir and `0o600` files via `std::os::unix::fs::OpenOptionsExt` (`O_NOFOLLOW` on Unix).
     - `TaskLogStore::new_persistent(session_path, config)` vs `TaskLogStore::in_memory(config)`: in-memory/injected sessions immediately report `LogAvailability::Unavailable` (`log_unavailable`) without creating arbitrary temp sidecar dirs.
     - Single bounded `tokio::sync::mpsc::channel::<WriterMsg>` serviced by one background writer task + `quiesce_for_delete(&self)` method (parallel to `ChangesLedger::quiesce_for_delete`): sends `FlushAndStop(oneshot::Sender<()>)`, awaits writer exit, closes open FDs so `remove_task_sidecar_dir` succeeds deterministically even on slower/locked FS; **called on ALL session shutdowns (root & child) as well as deletes**, preventing parent `remove_subagent_tree` cleanup from racing child writers.
     - Quota accounting via shared `AtomicU64` + mutex-protected task ledger: reserve exact bytes BEFORE queueing/writing; pipe reader pumps MUST enqueue via **non-blocking `try_send`** so a slow/blocked writer queue drops subsequent disk writes and marks `LogAvailability::Incomplete("slow_disk_backpressure")` immediately WITHOUT blocking the 2000ms / 200ms pipe drain window! On quota cap hit (or write/flush error), append only the fitting UTF-8/byte prefix, stop file writes for that task/session quota, retain total stream byte count, and set `LogAvailability`. Support explicit eviction of oldest *already-delivered* (`delivered == true && phase == Terminal`) log files to reclaim session quota and mark those records `LogAvailability::Evicted`.
     - Persist `tasks.meta.json` atomically (`write private temp + sync + rename`); keep in-memory operations running and surface `persistence_failed` diagnostic if metadata flush fails.
     - `read_log_page(task_id, offset, requested_len)`: reject cross-session/unknown task IDs; clamp `requested_len` to `MAX_LOG_PAGE_BYTES` (`64 * 1024`); read raw byte slice `[offset..offset+n]`, adjust end downward cleanly only when trailing bytes form an incomplete UTF-8 scalar sequence (unless EOF is genuinely invalid UTF-8, in which case `from_utf8_lossy` handles safely without skipping valid lead bytes), compute `next_offset`, `eof`, `completed`, `log_availability`.
     - Implement `remove_task_sidecar_dir(session_path)` using symlink-safe traversal (unlink children/files safely without following symlinks outside `.tasks/`).
  2. Wire optional `Arc<TaskLogStore>` reference into `TaskRegistry` (non-blocking bounded append hook + metadata updates).

- [ ] **Step 4: Run tests to verify pass**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline
  ```
  Expected: all `tools` tests pass.

- [ ] **Step 5: Commit Task 3**
  ```bash
  git add crates/tools
  git commit -m "tools: add bounded sidecar task log store with quotas, quiesce, and pagination"
  ```

---

### Task 4: Tools — Single-Knob `block_until_ms`, `DEFAULT_BACKGROUND_MAX_RUNTIME = 10h` Timeout Contract, Bounded Pipe Drain, PGID Exit Cleanup & Paginated `TaskOutput`

**Files:**
- Modify: `crates/tools/src/tool.rs`
- Modify: `crates/tools/src/tasks.rs`
- Modify: `crates/tools/src/implementations/bash.rs`
- Modify: `crates/tools/src/implementations/task_output.rs`
- Modify: `crates/tools/src/implementations/kill_task.rs`
- Modify: `crates/tools/tests/bash.rs`

**Interfaces:**
- *Consumes:* `process_group`, `tasks`, `task_logs`.
- *Produces:*
  - `ToolContext` carrying optional `call_id: Option<String>` + optional pre-armed output pump handoff slot (`output_pump_slot: Option<Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>>`) so `BashTool` takes pump ownership synchronously at background registration time (and Phase 2 call-scoped `BashRegistry` receives real `call_id`).
  - 4-field `BashArgs` (`command`, `timeout`, `description`, `block_until_ms`, omitting `background` and `is_background` from struct and public JSON Schema, preserving `deserialize_lenient_option_u64` and `schema::IntegerSchema`, removing `"enforced for foreground commands only"` from `timeout` schema text and documenting the 10h background max runtime cap).
  - `pub const DEFAULT_BACKGROUND_MAX_RUNTIME: Duration = Duration::from_secs(36_000)` (`10h` = `36_000_000ms`, matching `grok-build`'s `BACKGROUND_MAX_RUNTIME`) + `pub background_max_runtime: Duration` on `BashTool` (defaulting to `DEFAULT_BACKGROUND_MAX_RUNTIME`, overridable in tests).
  - Resolved deadline rules from Spec §5: foreground default `120_000ms`; `block_until_ms == Some(0)` or `block_until_ms > 0` (after handoff) without positive `timeout` uses `Some(spawned_at + self.background_max_runtime)` (10h default, NOT the 120s foreground deadline) so deadlocked background tasks expire with `TerminationReason::TimedOut`, release their active slot out of 32, and notify the model; explicit positive `timeout` applies end-to-end across foreground, background handoff, and pipe drain (clamped/capped at `300_000ms`); `timeout == Some(0)` behaves like `None`.
  - `TaskOutputArgs` supporting `task_id` / `task_ids` plus optional `offset: Option<u64>`, `length: Option<usize>` (single ID required; errors on multiple IDs + `offset`/`length`).
  - `KillTaskTool` calling `registry.kill_with_origin(id, StopOrigin::Model)` and formatting `KillOutcome::{Killed, AlreadyExited, NotFound}` cleanly.

- [ ] **Step 1: Write failing `bash.rs` / `task_output.rs` / `kill_task.rs` tests**
  In `crates/tools/tests/bash.rs`:
  - Update existing tests expecting old implicit 120s deadline on `block_until_ms > 0`, old `timeout` schema text, `background: true`, and legacy `"running"`/`"killed"`/`"signal"` formatting strings where updated; preserve lenient integer string parsing tests (`deserialize_lenient_option_u64`) and `IntegerSchema` checks; add:
  - `bash_schema_omits_background_and_is_background_exposes_block_until_ms`: inspect `BashTool::parameters()` JSON schema (must contain `block_until_ms`, must NOT contain `background` or `is_background`, and must update `timeout` description).
  - `bash_block_until_ms_positive_without_timeout_has_no_implicit_120s_deadline_and_respects_explicit_timeout`: verify `block_until_ms: 20` on a background sleep does NOT inherit the 120s foreground timeout, while explicit `timeout: 150, block_until_ms: 20` expires with `TerminationReason::TimedOut`, AND when `BashTool.background_max_runtime` is configured to a short test bound (e.g. `150ms`), a background task started with `block_until_ms: 0` or `block_until_ms: 20` without explicit `timeout` is automatically killed at `background_max_runtime` (`TerminationReason::TimedOut`) and releases its active slot in `TaskRegistry`!
  - `bash_descendant_holding_pipes_respects_timeout_and_2s_drain_cap_foreground_and_background`: test `sh -c 'sleep 1.2 &'` with `timeout: 100` in both foreground and background (`block_until_ms: 0`) modes -> expires around ~100ms (`< 600ms`), terminates `sleep 1.2`, reports `TimedOut` (NOT `exit 0`); also test natural exit where trapped descendant ignores `SIGTERM` holding stdout -> `DEFAULT_PIPE_DRAIN` (`<= 2s`, parameterized short test hook) closes readers, sets `output_drain_incomplete: true`, kills `-pgid`, then emits terminal.
  - `bash_natural_exit_eof_with_detached_pgid_grandchild_terminates_sleep_before_completed`: run `sh -c 'sleep 600 >/dev/null 2>&1 & exit 0'` in BOTH foreground and background -> verify `sleep 600` is terminated BEFORE `BashTool` returns (foreground) / `TaskCompleted` commits (background), and `cleanup_unconfirmed == false` (cleaning up test PID unconditionally on assert).
  - `task_output_pagination_respects_offset_length_and_rejects_multi_id_with_pagination`: write > `100 KiB` output, page through completely using `get_task_output` (`offset`/`length`), verify exact concatenated content == stdout, and verify passing both `task_ids: [...]` and `offset`/`length` returns tool validation error.

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --test bash --offline
  ```
  Expected: failures on new/updated contracts.

- [ ] **Step 3: Implement `tool.rs`, `bash.rs`, `task_output.rs`, and `kill_task.rs`**
  1. In `crates/tools/src/tool.rs`: add `pub call_id: Option<String>` and `pub output_pump_slot: Option<Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>>` (both default `None`) on `ToolContext` + `with_call_id(...)` / `with_output_pump_slot(...)` helpers.
  2. In `crates/tools/src/implementations/bash.rs`:
     - Replace `tokio::process::Command::new("/bin/sh")...process_group(0).kill_on_drop(true).spawn()` with `process_group::spawn_pgid_leader_with_pipes` (`std::process::Command` wrapped inside `ChildOwnershipGuard` + `tokio::net::unix::pipe::Receiver` adapters).
     - Remove `background` and `is_background` from `BashArgs`, keeping 4 `pub` fields (`command`, `timeout`, `description`, `block_until_ms`) with `#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]`.
     - Add `pub const DEFAULT_BACKGROUND_MAX_RUNTIME: Duration = Duration::from_secs(36_000);` (10h) and `pub background_max_runtime: Duration` on `BashTool` (initialized to `DEFAULT_BACKGROUND_MAX_RUNTIME` in `ToolBridge`).
     - Update `timeout` and `block_until_ms` schema text and `BashTool::description()` to document `block_until_ms` (`0` = immediate background, positive = wait then background), no implicit 120s background timeout, the 10h default background max runtime cap, explicit positive `timeout` applying end-to-end, workspace concurrency caveat, and that `block_until_ms` avoids needing shell `&`.
     - Resolve deadline:
       - `immediate_bg = args.block_until_ms == Some(0)`
       - `has_wait = args.block_until_ms.is_some_and(|ms| ms > 0)`
       - `timeout_ms = match args.timeout { Some(t) if t > 0 => Some(t.min(MAX_TIMEOUT_MS)), _ if !immediate_bg && !has_wait => Some(DEFAULT_TIMEOUT_MS), _ => None }`
       - For background execution (`immediate_bg` or `has_wait` after `block_until_ms` expires): `bg_deadline_at = Some(deadline_at.unwrap_or_else(|| spawned_at + self.background_max_runtime))` so every background task has a bounded deadline from `spawned_at` (`explicit timeout` if provided, otherwise `self.background_max_runtime`).
     - Reserve `TaskReservation` BEFORE spawning when `immediate_bg || has_wait`; if rejected (32 active or 256 undelivered), return explicit `ToolRunResult` error without spawning child!
     - Run unified process/drain/cleanup helper built on `process_group`:
       - Foreground mode: if child completes cleanly on foreground path before `block_until_ms`, drain bounded pipes + clean `-pgid` descendants + reap leader + apply `apply_state_dump` + drop any unused reservation -> return foreground result (keeping `output_pump_slot` untouched so caller awaits it!). If deadline hits first, transition to `Draining`, kill `-pgid`, short post-kill drain if stopped/timeout, reap, mark `TimedOut` + `cleanup_unconfirmed` if applicable, release reservation -> return explicit timeout failure (note state dump is NOT applied on killed/timed-out commands).
       - Background transition (on `immediate_bg` OR `block_until_ms` timer expiry): synchronously promote reservation -> live task inside `TaskRegistry` (which takes `output_pump_slot` AND emits `TaskStartEvent` immediately under registry ordering BEFORE releasing the background waiter gate!), spawn/release the background waiter with `bg_deadline_at` to drive `wait_leader_unreaped` + `Draining` (`2000ms` default, `<= 200ms` post-`SIGKILL` on stop, remaining deadline if `TimedOut`) + `terminate_controlled_pgid` + `reap_leader` + log flush + drop `out_tx` + await taken pump `JoinHandle` -> single `converge_terminal` commit + emit `TaskCompleteEvent`!
     - Note fast command guarantee: since `TaskStartEvent` is committed BEFORE background waiter is allowed to commit `TaskCompleteEvent` and `output_pump_slot` is transferred BEFORE waiter drops `out_tx`, even a 0ms `true` command in `block_until_ms=0` emits `TaskStarted` -> all `ToolOutputDelta`s -> `TaskCompleted` in strict order.
  3. In `crates/tools/src/implementations/task_output.rs`:
     - Add `offset: Option<u64>`, `length: Option<usize>` to `TaskOutputArgs` + JSON schema + multi-ID conflict rejection (`!ids.len() == 1 && (offset.is_some() || length.is_some())`).
     - When `offset.is_some() || length.is_some()`: call `TaskLogStore::read_log_page(...)` and include JSON/text fields (`next_offset`, `total_log_bytes`, `total_stream_bytes`, `completed`, `log_availability`, `integrity_note`, `termination_reason`, `cleanup_unconfirmed`).
     - In existing wait/snapshot path: preserve multi-ID snapshot/wait compatibility while enriching output with `phase` (`draining` vs `running`), `termination_reason`, `cleanup_unconfirmed`, `output_drain_incomplete`, and `log_availability` (do NOT confuse `Draining` with `Completed`).
  4. In `crates/tools/src/implementations/kill_task.rs`:
     - Call `self.tasks.kill_with_origin(&id, StopOrigin::Model).await` and preserve `Killed` / `AlreadyExited` / `NotFound` distinction.

- [ ] **Step 4: Run `tools` test suite to verify pass**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline
  ```
  Expected: all tests in `tools` pass.

- [ ] **Step 5: Commit Task 4**
  ```bash
  git add crates/tools
  git commit -m "tools: enforce Bash timeout/alias contracts, bounded drain, PGID cleanup, and log pagination"
  ```

---

### Task 5: Chat — `NoticeBook` Reconciliation, Compaction/Rewind Preservation, Non-Blocking `BackgroundTask` Taint & Sidecar-First Delete

**Files:**
- Modify: `crates/chat/src/usage.rs`
- Modify: `crates/chat/src/commands.rs`
- Modify: `crates/chat/src/handle.rs`
- Modify: `crates/chat/src/actor.rs`
- Modify: `crates/chat/src/compact.rs`
- Modify: `crates/chat/src/rewind.rs`
- Modify: `crates/chat/src/rewind_txn.rs`
- Modify: `crates/chat/src/persist.rs`
- Modify: `crates/chat/src/subagent_notice_tests.rs`

**Interfaces:**
- *Consumes:* `protocol::{BackgroundTaskNoticeDraft, BackgroundTaskNoticeItem, BackgroundTaskNoticeReceipt}`, `tools::remove_task_sidecar_dir`.
- *Produces:*
  - `ChatCommand::AppendBackgroundTaskNotice`, `ChatStateHandle::append_background_task_notice(draft: BackgroundTaskNoticeDraft) -> ChatResult<BackgroundTaskNoticeReceipt>`
  - `reconcile_notice_book` support for `ConversationItem::BackgroundTaskNotice` under distinct namespaced key (`bg_task_notice_key`)
  - `CheckpointTaint::is_blocking(&self) -> bool` returning `false` for `BackgroundTask` (and `BashExecuted`), `blocking_taints(taints: &[CheckpointTaint]) -> Vec<CheckpointTaint>` used by `prepare_rewind_transaction`
  - `persist::remove_session_artifacts` removing `.tasks/` sidecar BEFORE deleting `.meta.json` and `.jsonl`, failing before deleting `.jsonl` if sidecar removal fails.

- [ ] **Step 1: Write failing `chat` unit/integration tests**
  In `crates/chat/src/subagent_notice_tests.rs`, `crates/chat/src/rewind.rs`, and `crates/chat/src/persist.rs`:
  - `background_task_notice_deduplicates_on_delivery_id_and_reconciles_on_reopen`: append twice with same `delivery_id` -> second returns existing `notice_seq` without duplicating JSONL line; reopen session and run `reconcile_notice_book` -> advances `high_water` and records key cleanly; append new `delivery_id` -> gets `high_water + 1`.
  - `compaction_and_merge_rewind_history_retain_background_task_notice`: test `is_compactable`, `is_keepable_tail_item`, `skip_rewind_history_item`, `drop_working_tail`, and `merge_rewind_history` preserve `ConversationItem::BackgroundTaskNotice` alongside `SubagentNotice`.
  - `rewind_transaction_allows_background_task_taint_without_blocking`: construct `RewindPoint` with `CheckpointTaint::BackgroundTask` (and also verify mixed `[BackgroundTask, Subagent]` still blocks on `Subagent`); verify `prepare_rewind_transaction` succeeds when only `BackgroundTask` is present.
  - `remove_session_artifacts_deletes_tasks_sidecar_before_jsonl_and_preserves_jsonl_on_sidecar_failure`: create `.jsonl`, `.meta.json`, and `.tasks/task1.log`; normal removal cleans everything including `.tasks/`; when `.tasks/` deletion fails (e.g. unwritable parent dir / simulated error on `.tasks`), verify `.jsonl` and `.meta.json` remain intact so `/resume` can retry!

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p chat --offline
  ```
  Expected: fail on unimplemented methods/assertions.

- [ ] **Step 3: Implement `chat` changes**
  1. In `crates/chat/src/usage.rs`:
     - Add `pub fn bg_task_notice_key(delivery_id: &str) -> String` (distinct prefix e.g. `format!("bg_task\0{delivery_id}")` so it never collides with `agent_id\0submission_id`).
     - Update ALL `SubagentNotice` matches in `crates/chat/src/usage.rs` (including lines ~99, ~107, ~179 `estimate_items_tokens`, and ~257 `reconcile_notice_book`) so `ConversationItem::BackgroundTaskNotice` reconciles `NoticeBook` and accounts for uncovered/budget token usage identically to `SubagentNotice`.
  2. In `crates/chat/src/commands.rs`, `handle.rs`, and `actor.rs`:
     - Add `ChatCommand::AppendBackgroundTaskNotice { notice: BackgroundTaskNoticeDraft, reply: oneshot::Sender<ChatResult<BackgroundTaskNoticeReceipt>> }` and `ChatStateHandle::append_background_task_notice`.
     - Implement `append_background_task_notice` in `actor.rs` matching `append_subagent_notice` persistence/meta transaction ordering, and update ALL notice sequence/compaction/snapshot helpers in `crates/chat/src/actor.rs` (`max_notice_seq`, `uncovered_notice_tokens`, `anchor_matches`, `live_matches_snapshot`, `merge_compact_candidate`, lines ~1278–1380) to include `BackgroundTaskNotice`.
  3. In `crates/chat/src/compact.rs`:
     - Handle `ConversationItem::BackgroundTaskNotice(_)` identically to `ConversationItem::SubagentNotice(_)` in `is_compactable`, `is_keepable_tail_item`, `skip_rewind_history_item`, `drop_working_tail`, `merge_rewind_history`.
  4. In `crates/chat/src/rewind.rs` and `crates/chat/src/rewind_txn.rs`:
     - Add `CheckpointTaint::is_blocking(&self) -> bool` returning `false` for `BackgroundTask | BashExecuted`, `true` for `IncompleteCheckpoint | UnsupportedFile | SnapshotIo | Subagent`.
     - Update `prepare_rewind_transaction` to check `let blocking: Vec<_> = taints.iter().filter(|t| t.is_blocking()).cloned().collect(); if !blocking.is_empty() { return Err(PrepareError::Taints(blocking)); }` so advisory `BackgroundTask` never blocks history rewind while existing blocking tests remain untouched.
  5. In `crates/chat/src/persist.rs`:
     - Update `repair_unfinished_tool_calls` (lines ~488–496) to skip `ConversationItem::BackgroundTaskNotice(_)` alongside `SubagentNotice(_)`.
     - Update `remove_session_artifacts(session_path)`: remove `tools::remove_task_sidecar_dir(session_path)?` and images FIRST, then remove `.meta.json` and sidecar state, and remove `session_path` (`.jsonl`) LAST so any sidecar cleanup failure aborts before unlinking `.jsonl` / `.meta.json`.

- [ ] **Step 4: Run `chat` tests to verify pass**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p chat --offline
  ```
  Expected: all `chat` tests pass.

- [ ] **Step 5: Commit Task 5**
  ```bash
  git add crates/chat
  git commit -m "chat: support BackgroundTaskNotice, non-blocking taint, and sidecar-first deletion"
  ```

---

### Task 6: Shell & Agent — Ordered Task Events, Pre-Armed Pump, Barrier Update, `TaskLogStore` Wiring & Prompt Docs

**Files:**
- Modify: `crates/agent/templates/prompt.md`
- Modify: `crates/shell/src/session/events.rs`
- Modify: `crates/shell/src/session/tool_calls.rs`
- Modify: `crates/shell/src/session/spawn.rs`
- Modify: `crates/shell/src/host.rs`
- Modify: `crates/shell/src/session/mod.rs`
- Modify: `crates/shell/src/lib.rs`

**Interfaces:**
- *Consumes:* `tools::{TaskEventSink, TaskStartEvent, TaskCompleteEvent, TaskLogStore, TaskLogConfig, TaskRegistry, TerminationReason}`, `chat::rewind::CheckpointTaint`.
- *Produces:*
  - `SessionEvent::TaskStarted { session_id, task_id, tool_call_id, command, description, cwd, started_at_ms }`
  - `SessionEvent::TaskCompleted { session_id, task_id, tool_call_id, label, duration_ms, termination: TerminationReason, output_drain_incomplete: bool, cleanup_unconfirmed: bool, log_availability: LogAvailability, summary: String }`
  - `SessionEvent::BackgroundWakeStarted { turn_id: String, task_ids: Vec<String> }`
  - `ShutdownCleanupReport` re-exported from `shell`
  - Updated `mutation_lock_key` (`"get_task_output" | "kill_task" => MutationLockKey::None`).

- [ ] **Step 1: Write failing shell wiring/barrier/pump tests**
  In `crates/shell/tests/tool_lifecycle.rs` (or a new unit test block in `crates/shell/src/session/tool_calls.rs`):
  - `kill_task_uses_mutation_lock_key_none_when_file_write_lock_active`: assert `"kill_task"` resolves to `MutationLockKey::None`.
  - `fast_background_command_emits_task_started_before_task_completed_and_preserves_deltas`: execute `bash` with `command: "printf 'fast-out\\n'"` and `block_until_ms: 0` -> assert `SessionEvent` stream ALWAYS receives `TaskStarted` before `TaskCompleted`, and `ToolOutputDelta` containing `"fast-out"` arrives before `TaskCompleted`.
  - `background_bash_marks_checkpoint_taint_background_task`: execute a turn starting background bash (both `block_until_ms=0` and `block_until_ms>0` expiry) and assert current open `RewindPoint` contains `CheckpointTaint::BackgroundTask`.

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell tool_lifecycle --offline
  ```
  Expected: fail on missing `SessionEvent` variants / `kill_task` lock key assertion / missing taint.

- [ ] **Step 3: Implement event/wiring/prompt updates**
  1. In `crates/agent/templates/prompt.md`:
     - Update Bash / background task instructions: clarify `block_until_ms` (`0` for immediate background or positive wait) does not inherit an implicit 120s task timeout (bounded by the 10h background max runtime cap unless explicit positive `timeout` is set), explicit positive `timeout` runs until termination across foreground/background/drain, `block_until_ms` eliminates the need for trailing `&`, and `read_file`/`write_file` do not wait for background processes after `bash` releases its `Exclusive` lock (so await/query explicitly when outputs depend on the background job).
  2. In `crates/shell/src/session/events.rs`, `mod.rs`, `lib.rs`:
     - Add `TaskStarted`, `TaskCompleted`, and `BackgroundWakeStarted` variants to `SessionEvent`; re-export `tools::ShutdownCleanupReport` and related types cleanly.
  3. In `crates/shell/src/host.rs` and `crates/shell/src/session/spawn.rs`:
     - Instantiate `TaskLogStore` per session (`new_persistent` when `session_path` is file-backed, `in_memory` for ephemeral/memory sessions) using `SessionWiring` quota/config settings (`task_log_limit_bytes`, `session_log_limit_bytes`, `background_task_auto_wake`, defaulting `true` for root interactive TUI sessions, **`false` for `headless -p`, and `false` for child `finish_child_session` subagents**; if subagent auto-wake is explicitly enabled in config, any synthetic wake turn consumes child `max_turns` so subagents stay bounded); attach it to `TaskRegistry` and bind `owner_session_id` on `ToolBridge` / `TaskRegistry`.
     - Wire a serialized mpsc channel from `TaskRegistry`'s `TaskEventSink` -> BOTH `SessionActor` internal task-coordinator channel AND `SessionEventSender` (so `TaskStarted` ALWAYS hits both `SessionActor` and `SessionEventSender` ahead of `TaskCompleted`, even during `shutdown` or `turn_loop`). Note child sessions have their own isolated `TaskRegistry` + `TaskLogStore` + `SessionActor`, guaranteeing strict child/parent/sibling session isolation and ensuring child shutdown quiesces its log writer before parent `remove_subagent_tree`.
  4. In `crates/shell/src/session/tool_calls.rs`:
     - Change `mutation_lock_key`: move `"kill_task"` alongside `"get_task_output"` into `MutationLockKey::None`.
     - Replace cloning `out_tx` + post-call `pump_task_id` racy handoff with `tool_ctx.with_output_pump_slot(...)` + moving `out_tx` into `tool_ctx` directly:
       - If `BashTool` transferred to background, it ALREADY took the `JoinHandle` from `output_pump_slot` synchronously before unlocking the waiter!
       - If `tools.call(...)` returned normally without taking the pump slot, `tool_calls.rs` takes back and awaits the `JoinHandle` as before.
     - Immediately mark `ctx.rewind.mark_taint(CheckpointTaint::BackgroundTask)` whenever a turn starts or promotes a background bash task (or has an active background bash running at turn start/finish).

- [ ] **Step 4: Run `shell` and `agent` tests to verify pass**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p agent --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell tool_lifecycle --offline
  ```
  Expected: pass cleanly.

- [ ] **Step 5: Commit Task 6**
  ```bash
  git add crates/agent crates/shell
  git commit -m "shell: wire serialized task events, pre-armed pump, log store, and non-exclusive kill_task"
  ```

---

### Task 7: Shell — `SessionActor` Delivery Coordinator, Deduplication, User-First Batching & Synthetic Wake Turn

**Files:**
- Create: `crates/shell/src/session/tasks.rs`
- Modify: `crates/shell/src/session/mod.rs`
- Modify: `crates/shell/src/session/actor.rs`
- Modify: `crates/shell/src/session/turn.rs`
- Modify: `crates/shell/src/session/tool_calls.rs`

**Interfaces:**
- *Consumes:* `TaskStartEvent`, `TaskCompleteEvent`, `ChatStateHandle::append_background_task_notice`, `TurnRequest`.
- *Produces:*
  - `DeliveryState { Pending, Reserved { delivery_id }, Delivered { proof: DeliveryProof }, DiscardedBranch }`
  - `DeliveryProof { prompt_index: Option<u64>, kind: DeliveryProofKind /* NoticeSeq(u64) | ToolResultCallId(String) */ }` (relying on durable notice/tool IDs rather than volatile live `item_index: usize` which drifts across `rewind_history` and compaction)
  - `SessionTaskCoordinator`: single owner inside `SessionActor` serializing completion intake, tool-result commit dedup, batch building (capped by max tasks & max bytes per notice, leaving overflow `Pending`), real-user injection, idle synthetic wake turn scheduling (syncing `PromptQueueState` running state without fake `UserItem` / `prompt_index`), `Cancel` auto-wake suppression, and epoch serialization across rewind/compact.

- [ ] **Step 1: Write failing delivery-coordinator & actor tests**
  In `crates/shell/src/session/tasks.rs` and `crates/shell/tests/turn_loop.rs`:
  - `synthetic_wake_writes_background_task_notice_with_no_user_item_or_prompt_index`: complete a background task while session is idle with `auto_wake = true` -> assert wake emits `SessionEvent::BackgroundWakeStarted` and active `PromptQueueState` (NEVER `SessionEvent::PromptStarted`), history appends `BackgroundTaskNotice` (NEVER `ConversationItem::User`), and `meta.next_prompt_index` is unchanged!
  - `model_busy_defers_wake_and_real_user_prompt_preempts_with_batch_injection`: complete 2 tasks while a turn is mid-sampling, and queue a real user prompt -> assert running turn is NOT interrupted; when turn finishes, queued real user prompt starts first with `BackgroundTaskNotice` injected BEFORE/WITH that turn, cancels any synthetic wake, and persists notice atomically before delivery commits `Delivered`.
  - `batch_overflow_marks_only_included_subset_delivered_and_keeps_remainder_pending`: complete `N` tasks exceeding single-notice entry/byte budget -> assert first notice includes subset `K < N` with `remaining_pending == N - K`, ONLY those `K` tasks move `Reserved -> Delivered`, remaining `N - K` stay `Pending` (without losing `undelivered` capacity!), and next wake / user turn delivers remainder cleanly.
  - `terminal_get_task_output_or_kill_task_dedupes_only_after_tool_result_persists_and_cancel_suppresses_auto_wake`:
    - Test `get_task_output(timeout=10ms)` returning still-running -> remains `Pending`.
    - Test `get_task_output` returning terminal, followed by simulated persistence failure before commit -> stays `Pending`.
    - Test `get_task_output` returning terminal AND `persist_slots` committing `ToolResult` -> marks `Delivered` with `DeliveryProof { kind: ToolResultCallId(tool_call_id), .. }` and prevents duplicate wake!
    - Test user `Cancel` cancels in-flight wake/turn and sets `auto_wake_suppressed_until_user_prompt = true`; new tasks completing afterward still emit UI `TaskCompleted`, remain `Pending`, and do NOT wake model until the next real user prompt clears suppression.

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell session::tasks --offline
  ```
  Expected: fail cleanly (`module` / behavior absent).

- [ ] **Step 3: Implement `crates/shell/src/session/tasks.rs` & wire into `actor.rs` / `turn.rs` / `tool_calls.rs`**
  1. Build `SessionTaskCoordinator` inside `crates/shell/src/session/tasks.rs`:
     - Tracks every session task record `{ task_id, origin_bash_call_id: String, started_turn_prompt_index: Option<u64>, started_in_synthetic_wake: bool, origin_branch_active: bool, completion: Option<TaskCompleteEvent>, delivery: DeliveryState, reservation_held: bool }`.
     - Enforces single-coordinator invariants inside `SessionActor`:
       - `on_task_started(ev)`: captures BOTH `started_turn_prompt_index` (the turn's real/anchor `prompt_index` where the `bash` tool call originated, NOT global time) AND `started_in_synthetic_wake` + `origin_bash_call_id`, so even if `TaskCompleted` arrives later or a task originated inside a synthetic wake turn, branch attribution during `/rewind` stays unambiguous.
       - `on_terminal_tool_result_persisted(task_ids, tool_call_id, prompt_index)`: ONLY when `get_task_output` / `kill_task` reported terminal for a task AND `ChatStateHandle` committed its `ToolResult` (`tool_call_id`) into history, mark matching `Pending`/`Reserved` tasks as `Delivered { proof: DeliveryProof { prompt_index, kind: DeliveryProofKind::ToolResultCallId(tool_call_id) } }` and release their `TaskRegistry` `undelivered` slot!
       - `reserve_next_batch(max_entries, max_bytes) -> Option<(BackgroundTaskNoticeDraft, Vec<String>)>`: takes `Pending` items owned by active branch, packs up to `max_entries` AND `max_bytes`, sets `remaining_pending = total_pending - batch.len()`, stamps an attempt-stable `delivery_id` (UUID v7 stored on the reservation; kept identical across retry of that failed attempt, cleared if rolled back on `/rewind` so kept-branch tasks get a fresh `delivery_id` upon post-rewind re-delivery), moves ONLY included items `Pending -> Reserved { delivery_id }`!
       - `commit_batch_delivered(batch_ids, delivery_id, notice_seq, prompt_index)` vs `rollback_reservation(batch_ids, delivery_id)` (on notice persistence failure, unreserves cleanly back to `Pending` and emits error notice without spin-looping).
  2. Wire into `crates/shell/src/session/actor.rs` and `crates/shell/src/session/turn.rs`:
     - Real user prompt start: ALWAYS runs first! Clear `auto_wake_suppressed_until_user_prompt = false`; before spawning user turn model sampling, call `flush_pending_task_notices_before_user_turn`: append `BackgroundTaskNotice` batch (if any pending) via `chat.append_background_task_notice` cleanly BEFORE (or cleanly serialized after finalized state and before sampling the user prompt, remembering single-batch budget overflow loops cleanly across turns or notes `remaining_pending`), commit `Delivered` (`NoticeSeq(receipt.notice_seq)`) on success, then launch user turn!
     - After turn completion / finalization barrier: re-check queue! If real queued user input exists, run user turn; ELSE if `!cancelling && !rewinding && !shutting_down && !auto_wake_suppressed_until_user_prompt && auto_wake_enabled && coordinator.has_pending_for_wake()`:
       - Reserve batch -> persist `BackgroundTaskNotice` via `chat.append_background_task_notice` -> ONLY if persistence succeeds, mark `Delivered` + emit `SessionEvent::BackgroundWakeStarted { turn_id, task_ids }` + emit `PromptQueueState` running state (no `UserItem`, no `prompt_index` increment, so TUI hints/`Esc`/steer behave consistently during wake) + enter `TurnRequest::BackgroundWake` (binds child checkpoints/changes to latest committed `prompt_index` anchor!). If persistence fails, unreserve back to `Pending`, emit error `SessionEvent`, stop retrying automatically cleanly until next trigger/user action (never spin-loop).
     - On `Cancel`: interrupt active turn/synthetic wake, set `auto_wake_suppressed_until_user_prompt = true`, keep completed `Pending` items queued without releasing them so next user prompt receives them.
     - Note persistence failures on `NoticeBook`: notice write failures emit clear user error; `Pending` count stays accurate in `TaskRegistry`.

- [ ] **Step 4: Run `shell` tests to verify pass**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell session::tasks --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell turn_loop --offline
  ```
  Expected: pass cleanly.

- [ ] **Step 5: Commit Task 7**
  ```bash
  git add crates/shell
  git commit -m "shell: add SessionTaskCoordinator delivery state machine and synthetic wake turns"
  ```

---

### Task 8: Shell — Branch-Aware `/rewind` Proof Reset, Prioritized Compaction, Bounded Concurrent Shutdown & Delete Ordering

**Files:**
- Modify: `crates/shell/src/session/tasks.rs`
- Modify: `crates/shell/src/session/rewind_cmd.rs`
- Modify: `crates/shell/src/session/rewind_state.rs`
- Modify: `crates/shell/src/session/compact.rs`
- Modify: `crates/shell/src/session/actor.rs`
- Modify: `crates/shell/src/session/commands.rs`
- Modify: `crates/shell/src/session/handle.rs`
- Modify: `crates/tandrio/src/session_ui_tests.rs` (compile bridge: handle `SessionCommand::ConfirmShutdownWithReport` across all 15 exhaustive mock actor `match cmd` loops)

**Interfaces:**
- *Consumes:* `chat::rewind::{range_taints, CheckpointTaint}`, `TaskLogStore::quiesce_for_delete`, `TaskRegistry::shutdown_all_bounded`.
- *Produces:*
  - `SessionTaskCoordinator::on_rewind_committed(target_prompt_index: u64, surviving_items: &[ConversationItem])`
  - Prioritized `format_runtime_compaction_reminder` / `runtime_compaction_reminder` ordering (`Running/Draining` -> `Undelivered Completed (Pending/Reserved)` -> `Recent Delivered Completed` within `MAX_RUNTIME_TASKS`) AND complete `BackgroundTaskNotice` support in `crates/shell/src/session/compact.rs` notice-retention helpers (`summarizer_source`, `compact_stage_items`, `retained_notices`, `required_notices`, `tail_source`, `lost_notices`, `is_skeleton_keepable`)
  - Backward-compatible `SessionHandle::shutdown(&self) -> Result<(), String>` preserved for existing callers + new `SessionHandle::shutdown_with_report(&self) -> Result<ShutdownCleanupReport, String>` (`SessionCommand::ConfirmShutdownWithReport`) + default receipt timeouts (`DEFAULT_HANDLE_RECEIPT_TIMEOUT = 5s`, `DEFAULT_HANDLE_CLEANUP_TIMEOUT = 15s`, overridable via `with_receipt_timeout(Duration)` / `set_receipt_timeout(Duration)`) across all `SessionHandle` `oneshot` and `ShutdownGate` awaits
  - Coordinator/actor serialization inside `poll_rewind` and `run_manual_compact` (`crates/shell/src/session/actor.rs`) ensuring completed tasks cannot sneak onto old branch across `guard.commit()` or get mis-attributed after compaction.

- [ ] **Step 1: Write failing rewind, compaction, and shutdown tests**
  In `crates/shell/tests/rewind.rs` and `crates/shell/src/session/compact.rs`:
  - `rewind_discards_pruned_branch_task_wake_and_resets_kept_branch_proof_to_pending`:
    - Setup Turn 1 (starts Task A, still kept branch) -> Turn 2 (commits notice/tool-result proof for Task A in `[cut..]`, starts Task B, AND also test a synthetic wake task started inside the cut branch plus a compacted history where live indices differ from `rewind_history`) -> `/rewind` to Turn 2 (`new_items = items[..cut]` strips Task B, strips any wake task after cut, AND strips Task A's delivery proof!).
    - Assert: Task B (and any `started_turn_prompt_index == None` uncertain task!) is marked `origin_branch_active = false` (`DiscardedBranch`), stops generating auto-wake, releases its undelivered slot, yet remains queryable/stoppable and shuts down on close.
    - Assert: Task A (started BEFORE cut) has its `Delivered` proof (`NoticeSeq` or `ToolResultCallId` absent from `new_items`) reset to `Pending` and re-delivers on the surviving branch!
  - `rewind_succeeds_even_when_reset_pushes_undelivered_to_or_above_256_blocking_only_new_admissions`: pre-fill `256` undelivered slots, reset 1 kept-branch `Delivered` task across `/rewind` (`257` temporarily undelivered) -> assert `/rewind` succeeds cleanly, restored task delivers on new branch, and ONLY new `bash(block_until_ms=0)` admissions fail until undelivered `< 256`.
  - `rewind_with_background_task_taint_returns_advisory_taint_and_does_not_block`: verify `run_rewind` commits cleanly even when `CheckpointTaint::BackgroundTask` is present, and populates `RewindReport.taints` with non-blocking advisory taints covering `[target..]`.
  - `compaction_runtime_reminder_prioritizes_active_and_undelivered_over_old_delivered_and_retains_notices`: insert 25 completed delivered tasks + 2 running + 2 undelivered -> assert `format_runtime_compaction_reminder` keeps ALL running/draining & undelivered tasks before filling leftover `MAX_RUNTIME_TASKS` slots with recent delivered tasks; also verify `BackgroundTaskNotice` stays preserved across `summarizer_source` / `retained_notices` / `tail_source` / `is_skeleton_keepable`.
  - `session_delete_stops_admissions_shuts_down_concurrently_quiesces_logs_and_deletes_sidecar_first`: delete session while task writes logs & ignores `SIGTERM` -> assert shutdown finishes within `SHUTDOWN_BUDGET`, writer quiesces cleanly on both non-delete close AND delete, `.tasks/` deletes cleanly, `.jsonl` deletes only AFTER `.tasks/`, `SessionHandle::shutdown()` preserves `Result<(), String>` compat, and `shutdown_with_report()` returns unconfirmed IDs cleanly.
  - `session_handle_await_receipt_times_out_loudly_when_actor_holds_channel_without_replying`: construct a `SessionHandle` with a short `receipt_timeout` (e.g. `50ms`) whose peer holds `mpsc::UnboundedReceiver<SessionCommand>` and stores received commands without dropping or replying; assert `items()`, `delete()`, `set_model()`, `set_route()`, `set_effort()`, `auto_compact_threshold_percent()`, `snapshot_for_subagent()`, and `shutdown_with_report()` all fail within ~50ms with an explicit timeout error instead of hanging forever.

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell rewind --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell compact --offline
  ```
  Expected: fail on missing branch reset, missing prioritized reminder, missing advisory taints.

- [ ] **Step 3: Implement rewind, compaction, and shutdown coordination**
  1. In `crates/shell/src/session/tasks.rs`, `crates/shell/src/session/rewind_cmd.rs`, and `crates/shell/src/session/actor.rs`:
     - Wire coordinator epoch/event draining cleanly inside `SessionActor`'s `poll_rewind` and `run_manual_compact` `tokio::select!` loops (do NOT let rewind/compact stall coordinator events or let post-commit tasks bind to the stale branch before `on_rewind_committed` runs).
     - Upon `chat_guard.commit().await` inside `run_rewind`, pass `surviving_items = &new_items` (from `rewind_history()[..cut]`, NOT stale `live item_index`) to `coordinator.on_rewind_committed(target_prompt_index, surviving_items)`:
       - Extract sets `surviving_tool_call_ids` (from `BackendToolCall`/`ToolResult`) and `surviving_notice_seqs` (from `BackgroundTaskNotice`) directly from `surviving_items`.
       - Check branch membership explicitly via pattern match (NEVER `Option::cmp` where `None < Some(_)` evaluates `None >= Some(x)` as `false`!):
         ```rust
         let in_pruned_branch = match record.started_turn_prompt_index {
             None => true, // conservatively discard uncertain branch (§8 item 5)
             Some(idx) if idx >= target_prompt_index => true,
             Some(_) => record.started_in_synthetic_wake && !surviving_tool_call_ids.contains(&record.origin_bash_call_id),
         };
         ```
       - If `in_pruned_branch`: transition to `DiscardedBranch` (`origin_branch_active = false`), clear `Reserved`, release `undelivered` reservation in `TaskRegistry`.
       - Else (kept branch) AND `DeliveryState::Delivered { proof }`: check `proof_survived = match proof.kind { NoticeSeq(seq) => surviving_notice_seqs.contains(&seq), ToolResultCallId(ref id) => surviving_tool_call_ids.contains(id) }`. If `!proof_survived`: reset to `Pending` and re-acquire `TaskRegistry`'s undelivered tracking counter **via `force_reclaim_undelivered_slot()` (which increments count even if `>= 256` without failing `/rewind`, blocking only `reserve_capacity` calls until `< 256`)**!
     - Collect advisory `range_taints(&points, target)` filtered to `!t.is_blocking()` (including active running background task warning via `CheckpointTaint::BackgroundTask` if a live task has no checkpoint taint recorded yet) and attach to `RewindReport.taints`.
  2. In `crates/shell/src/session/compact.rs`:
     - Update ALL `SubagentNotice` matches in `crates/shell/src/session/compact.rs` (`summarizer_source`, `compact_stage_items`, `retained_notices`, `required_notices`, `tail_source`, `lost_notices`, `is_skeleton_keepable`, lines ~214–1165) to include `ConversationItem::BackgroundTaskNotice` alongside `SubagentNotice`!
     - Sort `TaskRecordSnapshot` slices in `format_runtime_compaction_reminder` / `runtime_compaction_reminder` (`Running | Draining` first -> `Pending | Reserved` undelivered next -> most recent `Delivered`, capped at `MAX_RUNTIME_TASKS = 20`) and annotate branch-discarded vs kept/undelivered clearly without dumping full logs.
  3. In `crates/shell/src/session/actor.rs`, `commands.rs`, `handle.rs`:
     - In `begin_shutdown_or_delete`:
       1. Immediately reject new tool/task admissions on `TaskRegistry` (`registry.close_admissions()`).
       2. Await subagent shutdown + run `let report = ctx.bridge.tasks.shutdown_all_bounded(SHUTDOWN_BUDGET).await;` concurrently with other teardown rather than 32x sequential 2s loops!
       3. Flush final `TaskCompleted` events (for terminal transitions reached during shutdown) if `is_delete == false`, AND call `log_store.quiesce_for_delete().await` unconditionally on **BOTH `Shutdown` and `Delete`** (so child subagent writers always quiesce before parent `remove_subagent_tree`, alongside `ChangesLedger::quiesce_for_delete().await`).
       4. On `Delete`: if `!report.cleanup_unconfirmed_task_ids.is_empty()` or `chat.delete().await` (which calls `remove_session_artifacts`, deleting `.tasks/` BEFORE `.jsonl`) returns error, return `Err(...)` preserving retryability (`remove_session_artifacts` leaves `.jsonl`/`.meta.json` intact if `.tasks/` failed) and report unconfirmed task IDs cleanly!
       5. Unify `ShutdownGate` (`crates/shell/src/session/handle.rs:31-46`) and `SessionActor`'s final shutdown completion state around `Result<ShutdownCleanupReport, String>`: add `SessionCommand::ConfirmShutdownWithReport` + `SessionHandle::shutdown_with_report(&self) -> Result<ShutdownCleanupReport, String>`, make `SessionHandle::shutdown(&self) -> Result<(), String>` a thin wrapper sharing the **same** `ShutdownGate` (so concurrent/repeated calls to `shutdown()` and `shutdown_with_report()` always receive the same report), and keep `SessionCommand::ConfirmShutdown` handled in `actor.rs` so direct test senders (e.g. `crates/shell/tests/subagents.rs:786`) continue working without change.
       6. Add default receipt timeout enforcement in `crates/shell/src/session/handle.rs`: define `pub const DEFAULT_HANDLE_RECEIPT_TIMEOUT: Duration = Duration::from_secs(5)` and `pub const DEFAULT_HANDLE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(15)`, store optional override `receipt_timeout_override: Arc<Mutex<Option<Duration>>>` (with `with_receipt_timeout` / `set_receipt_timeout` helpers), and wrap all `oneshot` / `ShutdownGate` receipt awaits (`items`, `delete`, `set_model`, `replace_routes`, `replace_routes_with_provider_origins`, `set_route`, `set_effort`, `auto_compact_threshold_percent`, `snapshot_for_subagent`, `shutdown_with_report`, `await_shutdown_receipt`, plus Phase 2 `list_tasks`, `read_task_log_page`, `kill_task_from_ui`, `background_active_bash`) in `tokio::time::timeout(...)`, returning an explicit loud error (`"session actor timed out waiting for <op> receipt after ..."` / `TransferError::Other(...)`) when the peer neither replies nor drops the channel.
       7. Update all 15 exhaustive `match cmd` mock loops in `crates/tandrio/src/session_ui_tests.rs` to handle `SessionCommand::ConfirmShutdownWithReport { respond_to } => { let _ = respond_to.send(Ok(ShutdownCleanupReport::default())); break; }` so the workspace test build compiles cleanly at this commit.

- [ ] **Step 4: Run `shell` tests and workspace test compile check to verify pass**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell rewind --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell compact --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: pass cleanly with zero missing `SessionCommand` match errors.

- [ ] **Step 5: Commit Task 8**
  ```bash
  git add crates/shell crates/tandrio/src/session_ui_tests.rs
  git commit -m "shell: wire branch-aware rewind resets, prioritized compaction, and bounded shutdown"
  ```

---

### Task 9: Tandrio — Config, Headless `-p` Shutdown/Exit Diagnostics, `/new`/`/resume`/`/clear` Bounded Cleanup, TUI Completion Lines, Wake Handling & `/rewind` Warning

**Files:**
- Modify: `crates/tandrio/src/config.rs`
- Modify: `crates/tandrio/src/lib.rs`
- Modify: `crates/tandrio/src/headless.rs`
- Modify: `crates/tandrio/src/ui/session_view.rs`
- Modify: `crates/tandrio/src/session_ui/runtime.rs`
- Modify: `crates/tandrio/src/session_ui/commands.rs`
- Modify: `crates/tandrio/src/session_ui/event_loop.rs`
- Modify: `crates/tandrio/src/session_ui/mod.rs` (update `settings_replaced_session_inherits_threshold` so its dummy old handle drops `cmd_rx` or answers `ConfirmShutdownWithReport` instead of hanging `install_prepared_session`)
- Modify: `crates/tandrio/src/session_ui/overlay_build.rs`
- Modify: `crates/tandrio/src/session_ui/session_ops.rs`
- Modify: `crates/tandrio/src/tui/transcript.rs`
- Modify: `crates/tandrio/src/tui/scrollback.rs`
- Modify: `crates/tandrio/src/tui/render.rs`
- Modify: `crates/tandrio/src/tui/overlays/rewind.rs`
- Modify: `crates/tandrio/src/tui/app/overlay_commands.rs`

**Interfaces:**
- *Consumes:* `shell::{SessionEvent::{TaskStarted, TaskCompleted, BackgroundWakeStarted}, ShutdownCleanupReport, SessionHandle::shutdown, SessionHandle::shutdown_with_report}`, `protocol::ConversationItem::BackgroundTaskNotice`.
- *Produces:*
  - `Config` fields (`#[serde(default)] pub background_task_auto_wake: Option<bool>`, `pub task_log_limit_mib: Option<u64>`, `pub task_log_session_limit_mib: Option<u64>`) mapped onto `SessionWiring` (`background_task_auto_wake` defaults `true` in TUI, always `false` in `headless -p` and child subagents).
  - `headless.rs`: awaits `handle.shutdown_with_report().await` + inspects `ShutdownCleanupReport`; if `!cleanup_unconfirmed_task_ids.is_empty()` prints diagnostic containing task IDs to `stderr` and maps exit code `0 -> 1` (non-zero unchanged).
  - `session_ui/session_ops.rs`: `install_prepared_session` (`/new`, `/resume`) and `handle_clear` (`/clear`) await bounded `shutdown_with_report().await` (surface warning if `cleanup_unconfirmed_task_ids` is non-empty) rather than fire-and-forget `SessionCommand::Shutdown`.
  - TUI idempotent per-session `reported_completed_tasks: HashSet<String>` avoiding duplicate completion lines on session switch/reconnect/replay; `BackgroundWakeStarted` + synced `PromptQueueState` starts turn indicator without `echo_user`; `/rewind` shows `BackgroundTask` advisory warning before confirmation (without modifying existing `RewindPick`/`OverlayOpen::RewindConfirm` struct literal signatures!) AND surfaces `BackgroundTask` taint advisory in `show_rewind_report`.

- [ ] **Step 1: Write failing `tandrio` headless & UI tests**
  In `crates/tandrio/tests/headless.rs` and `crates/tandrio/src/session_ui_tests.rs` / `crates/tandrio/src/tui/app/tests/session.rs`:
  - `headless_waits_for_session_shutdown_and_sets_exit_code_1_on_cleanup_unconfirmed`: run headless `-p` command leaving background work; verify `handle.shutdown_with_report().await` executes cleanly without spawning a follow-up wake turn, keeps `stdout` format untouched, writes `cleanup_unconfirmed` task IDs to `stderr` when unconfirmed, exits `1` when original exit code was `0`, and keeps original non-zero exit code when already non-zero.
  - `session_replacement_and_clear_await_outgoing_shutdown_before_installing_next_session`: verify `/new`, `/resume`, and `/clear` wait for the outgoing session's bounded cleanup report before activating the replacement session or clearing session files.
  - `tui_emits_single_task_completion_line_per_task_across_replay_and_does_not_echo_fake_user_on_wake`: feed `SessionEvent::TaskCompleted` twice or across session restore -> single visible completion line; feed `SessionEvent::BackgroundWakeStarted` (plus `PromptQueueState`) -> turn indicator & active-turn hints stay consistent WITHOUT calling `echo_user`, and `TranscriptEntry::BackgroundTaskNotice` renders cleanly when restoring `ConversationItem::BackgroundTaskNotice`.
  - `rewind_with_background_task_warns_user_without_blocking_confirm_and_shows_report_advisory`: open `/rewind` while background bash ran/runs -> confirm view renders non-blocking advisory warning ("files modified by background tasks are not rolled back") AND `show_rewind_report` displays `BackgroundTask` advisory line.

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --test headless --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio session_ui_tests --offline
  ```
  Expected: fail on missing headless shutdown/exit handling, fire-and-forget session switches, TUI completion/wake events, and rewind warnings.

- [ ] **Step 3: Implement `tandrio` Phase 1 UI/config/headless updates**
  1. In `crates/tandrio/src/config.rs` & `lib.rs`: add config fields + `SessionWiring` mapping (`background_task_auto_wake.unwrap_or(true)` for interactive TUI; forced `false` in `headless.rs`).
  2. In `crates/tandrio/src/headless.rs`: keep first-turn return semantics intact; remove the early `return` on `handle.shutdown_subagents().await` failure (lines ~123–131) so `handle.shutdown_with_report().await` **always** runs afterward regardless of subagent cleanup outcome; collect both subagent failure diagnostics and any `cleanup_unconfirmed_task_ids` / shutdown error onto `stderr`, and map `exit_code == 0 => 1` if either failed (non-zero unchanged). Preserve exhaustive `match` for `TaskStarted` / `TaskCompleted` / `BackgroundWakeStarted` (headless prints bounded optional status to `stderr` or stays clean without altering `stdout` protocol).
  3. In `crates/tandrio/src/session_ui/session_ops.rs` and `crates/tandrio/src/session_ui/mod.rs`: replace fire-and-forget `handle.send(SessionCommand::Shutdown)` in `install_prepared_session` (`/new`, `/resume`) and `handle_clear` (`/clear`) with awaited bounded `shutdown_with_report().await` (emitting diagnostic notice if `cleanup_unconfirmed` occurs) before installing the replacement session / clearing state; update `settings_replaced_session_inherits_threshold` (`mod.rs:2925`) so its dummy outgoing `SessionHandle` drops `cmd_rx` or answers `ConfirmShutdownWithReport` instead of deadlocking `install_prepared_session`. (Note: `UninstalledHandleGuard::drop` retains non-blocking `Shutdown` for un-installed failure paths.)
  4. In `crates/tandrio/src/session_ui/{runtime,commands,event_loop}.rs`:
     - Add `reported_completed_tasks: HashSet<String>` on `SessionRuntime` (cleared only when switching to a brand-new `SessionHandle` via `/new`/`/clear`/`/resume`, populated from restored `ConversationItem` notices/terminal metadata on restore so re-attaching never duplicates rows!).
     - Handle `SessionEvent::TaskCompleted { ... }` -> emit ONE clear human-readable `view.system(...)` line distinguishing completed/failed/timed-out/stopped-by-user/stopped-by-model/cleanup-unconfirmed/drain-incomplete/log-status (using `SystemKind::Error` / warning style on non-zero/timeout/cleanup-unconfirmed, `Info` on clean `0`), deduplicated via `reported_completed_tasks`.
     - Handle `SessionEvent::BackgroundWakeStarted { .. }` (together with `PromptQueueState` emitted by `SessionActor`) by calling `view.begin_turn()` / `view.apply_event(event)` WITHOUT `view.echo_user(...)`!
     - Propagate non-blocking `BackgroundTask` advisory warning via `SessionView::set_rewind_background_warning(Option<String>)` (default no-op on trait) when opening `/rewind` if open checkpoints have `CheckpointTaint::BackgroundTask` OR live/unconfirmed tasks exist, and render it inside `OverlayHost` / `overlays/rewind.rs` (`RewindState::Confirm`) + `overlay_build::show_rewind_report` cleanly without breaking `RewindPick` / `OverlayOpen::RewindConfirm` literals.
  5. In `crates/tandrio/src/tui/{transcript,scrollback,render}.rs`:
     - Replace the Task 1 placeholder in `transcript.rs` with `TranscriptEntry::BackgroundTaskNotice` (system-rendered notice summary, NEVER `TranscriptEntry::User`) and keep `scrollback` / `render` formatting clean.

- [ ] **Step 4: Run `tandrio` Phase 1 tests to verify pass**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --test headless --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio session_ui --offline
  ```
  Expected: all pass.

- [ ] **Step 5: Commit Task 9**
  ```bash
  git add crates/tandrio
  git commit -m "tandrio: add headless shutdown diagnostics, TUI completion lines, wake UI, and rewind warnings"
  ```

---

### Task 10: Phase 1 Integration & Verification Milestone Gate

**Files:**
- Create: `crates/shell/tests/background_tasks.rs`
- Modify: `crates/tandrio/tests/headless.rs`

**Interfaces:**
- *Consumes:* Full `tools -> chat -> shell -> tandrio` Phase 1 stack + scripted/mock `SamplerHandle` and `AgentHost`.
- *Produces:* End-to-end integration test coverage for all 9 items of Spec §12 Phase 1 AND full Phase 1 per-crate verification run before any Phase 2 work starts.

- [ ] **Step 1: Implement end-to-end Phase 1 integration tests**
  In `crates/shell/tests/background_tasks.rs` cover end-to-end flows with scripted mock samplers, real `AgentHost`, real `sh` child processes, and real sidecar persistence on `tempdir`:
  1. Mode matrix (`block_until_ms=0`, `block_until_ms>0` no 120s timeout, explicit `timeout`, default background max runtime `DEFAULT_BACKGROUND_MAX_RUNTIME` expiring deadlocked background tasks with `TimedOut` + freeing active slot + waking model, and schema omitting `background`/`is_background`).
  2. All terminal reasons (`Exited`, `Signaled`, `TimedOut`, `ModelStopped`, `UserStopped`, `SessionClosed`, `InterruptedOnRestart`, `WaitError`) + natural exit vs `kill_task` race yielding single convergence & `AlreadyExited`.
  3. Descendant pipe hold (`sleep` holding stdout with `timeout=100ms`), `2s` drain cap, `UserStopped` `<=200ms` post-`SIGKILL` drain, 32-task concurrent `SessionClosed` shutdown under budget, AND `sleep 600 >/dev/null 2>&1 & exit 0` verified terminated before `TaskCompleted` commits + `cleanup_unconfirmed` on ownership loss / stuck descendant (`setsid` documented behavior tested without hang).
  4. `TaskStarted` before `TaskCompleted` + zero lost `ToolOutputDelta` on fast background commands.
  5. Model idle wake (no `UserItem`, no `prompt_index`, `BackgroundWakeStarted`), busy deferral, real user preempting synthetic wake + batch injection, multi-task overflow split keeping remaining `Pending`, `auto_wake=false` injection on next user turn, parallel tool group ordering (`normalize_subagent_notices` preserved across Messages/Responses/Chat Completions).
  6. `get_task_output` timeout still-running stays `Pending`, simulated chat persistence error unreserves without dropping, `Cancel` pauses auto-wake until next user prompt, `Send now` / delete / rewind concurrency.
  7. >64 KiB & session quota pagination, slow-disk writer degradation (`log_incomplete`), oldest-delivered eviction (`log_evicted`), non-persistent `log_unavailable`, active limit `32` (including slot release after `background_max_runtime` expiry allowing the 33rd task), undelivered limit `256`, `MAX_COMPLETED_TASKS = 64` memory pruning protecting `Pending`/`Reserved`, reopen after restart -> `InterruptedOnRestart` (no auto-wake, no PID kill), child/parent session isolation.
  8. `/rewind` cross-branch discard & `[cut..]` proof reset (including `256` boundary without failing `/rewind` and blocking new admissions), `CheckpointTaint::BackgroundTask` non-blocking behavior, compaction prioritization, concurrent workspace write + `kill_task` `MutationLockKey::None`.
  9. Headless `-p` (in `crates/tandrio/tests/headless.rs`) verification for stdout stability + `shutdown_with_report()` + `cleanup_unconfirmed` `stderr` & exit `0 -> 1`, `/new`/`/resume`/`/clear` awaited session shutdown, and `SessionHandle` default receipt timeout failing loudly when the peer neither replies nor drops the channel.

- [ ] **Step 2: Run full Phase 1 verification gate across all crates**
  Run sequentially (all offline with workspace target dir):
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p chat --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p agent --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --test background_tasks --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --test headless --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline
  ```
  **MILESTONE GATE:** Do NOT proceed to Phase 2 until every test suite above exits `0` with zero skipped/failing Phase 1 checks.

- [ ] **Step 3: Commit Task 10**
  ```bash
  git add crates/shell/tests/background_tasks.rs crates/tandrio/tests/headless.rs
  git commit -m "test: add Phase 1 end-to-end background task lifecycle verification suite"
  ```

---

## Phase 2: User Management (`/tasks` Panel & `Ctrl+B` Foreground Transfer)

### Task 11: Tools & Shell — Call-Scoped `BashRegistry` Atomic Transfer, `private_state_file` Handoff & Session Task Management APIs

**Files:**
- Modify: `crates/tools/src/tool.rs` (ensure `call_id` passed in `ToolContext` if not already moved to Task 4)
- Modify: `crates/tools/src/bridge.rs`
- Modify: `crates/tools/src/implementations/bash.rs`
- Modify: `crates/tools/src/tasks.rs`
- Modify: `crates/shell/src/session/tool_calls.rs` (propagate `.with_call_id(call_id.clone())` in `execute_prepared` before `ToolSnapshot::call`, because production never calls `ToolBridge::call`)
- Modify: `crates/shell/src/session/commands.rs`
- Modify: `crates/shell/src/session/actor.rs`
- Modify: `crates/shell/src/session/handle.rs`
- Modify: `crates/tools/tests/bridge.rs`
- Modify: `crates/tandrio/src/session_ui_tests.rs` (compile bridge: handle `ListTasks`/`ReadTaskLogPage`/`KillSessionTask`/`BackgroundActiveBash` across all 15 exhaustive mock actor loops)

**Interfaces:**
- *Consumes:* `process_group`, `task_logs`, `tasks::TaskRegistry`, `shell_state::private_state_file`, `ToolContext::call_id`.
- *Produces:*
  - `execute_prepared` (`crates/shell/src/session/tool_calls.rs`) injecting `call_id` into `ToolContext` before `tools.call(...)` (`ToolSnapshot::call`), plus `ToolBridge::call` propagating real non-empty `call_id: &str` when `ctx.call_id.is_none()` (replacing ignored `_call_id`)
  - `ActiveBashCallState { Spawned { call_id, pgid, transfer_tx }, Transferring, Transferred, Finishing }` inside `BashRegistry` + RAII `ForegroundBashGuard` ensuring panic/abort/early-exit always transitions out of `Spawned` and emits `ForegroundBashCleared { call_id }` (replacing bare `Arc<Mutex<Option<i32>>>` while keeping `active_calls()` / `kill_all_background` compat!)
  - `TransferError { NoActiveSpawnedBash, AlreadyFinishing, AlreadyTransferred, CapacityFull(String) }`
  - `BashTool` foreground-to-background channel: moves `child`, readers, background deadline (`bg_deadline = if has_explicit_timeout { deadline_at } else { Some(spawned_at + self.background_max_runtime) }`, clearing the implicit foreground-only 120s timer and replacing it with the 10h `background_max_runtime` backstop so a transferred job obeys §5 background lifetime semantics), output accumulator, `out_tx`, `output_pump_slot`, and **`private_state_file` (`NamedTempFile`)** into the background waiter BEFORE returning `ToolRunResult` (skipping `apply_state_dump`, holding `private_state_file` alive until terminal reap so main shell's `> state_path` never writes an orphan file, and returning updated `TaskStartInfo` / `task_id`).
  - `SessionCommand::{ListTasks, ReadTaskLogPage, KillSessionTask, BackgroundActiveBash}` and corresponding `SessionHandle` methods (`list_tasks`, `read_task_log_page`, `kill_task_from_ui`, `background_active_bash` — each wrapped in `SessionHandle`'s default receipt timeout so an unresponsive peer fails loudly within the timeout) + `SessionEvent::{ForegroundBashSpawned { call_id }, ForegroundBashCleared { call_id }}` (so TUI knows immediately when a foreground `bash` has genuinely spawned vs is still `AwaitingPermission`!).

- [ ] **Step 1: Write failing transfer & shell handle tests**
  In `crates/tools/tests/bridge.rs` and `crates/shell/tests/background_tasks.rs`:
  - `bash_registry_transfer_hands_over_process_output_and_private_state_file_without_cwd_pollute`: start slow foreground `bash` (`cd /tmp && sleep 60`) -> wait for `ForegroundBashSpawned` -> call `background_active_bash` -> assert: (a) command is NOT restarted, (b) `BashTool` returns `ToolRunResult` with new `task_id`, (c) session `ShellState` cwd is NOT modified by `cd /tmp` (`apply_state_dump` skipped), (d) `private_state_file` tempfile path STILL exists while running and is deleted cleanly AFTER background task reaches `Terminal`, (e) when no explicit `timeout` was passed, transferred task uses `BashTool.background_max_runtime` rather than `None` or `120s`.
  - `transfer_rejects_cleanly_on_capacity_limit_without_killing_foreground`: saturate `32` background tasks, attempt `background_active_bash` on running foreground bash -> returns `Err(CapacityFull)`, foreground bash stays running and finishes normally!
  - `transfer_race_with_exit_and_post_transfer_foreground_cancel_isolated`: race transfer against immediate natural exit (already `Finishing` -> `AlreadyFinishing`); in a second test, succeed transfer then trigger foreground `CancellationToken::cancel()` -> verify new background task stays `Running` cleanly!
  - `session_handle_ui_task_apis_enforce_session_isolation_propagate_call_id_and_timeout_when_unanswered`: run through real `SessionActor` / `execute_prepared` (`ToolSnapshot::call`) path to assert `ForegroundBashSpawned { call_id }` carries non-empty real tool call ID (NOT bypassed because `ToolBridge::call` isn't called in production!), verify `kill_task_from_ui` / `read_task_log_page` cannot affect a child session's task ID, and verify `list_tasks` / `read_task_log_page` / `kill_task_from_ui` / `background_active_bash` fail loudly within `receipt_timeout` if the peer holds `cmd_rx` and `respond_to` open without replying.

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --test bridge --offline
  ```
  Expected: fail cleanly (`BackgroundActiveBash` / transfer APIs missing).

- [ ] **Step 3: Implement `BashRegistry` atomic transfer, production `call_id` injection, and `SessionHandle` APIs**
  1. In `crates/shell/src/session/tool_calls.rs`, `crates/tools/src/bridge.rs`, and `crates/tools/src/implementations/bash.rs`:
     - In `execute_prepared` (`tool_calls.rs:1312-1324`), attach `.with_call_id(call_id.clone())` to `tool_ctx` BEFORE calling `tools.call(tool_ctx, ...)` (production runs `ToolSnapshot::call` directly rather than `ToolBridge::call`), **and** update `ToolBridge::call` (`bridge.rs:296-304`) to populate `ctx.with_call_id(call_id)` when `ctx.call_id.is_none() && !call_id.is_empty()` for direct bridge callers/tests.
     - Upgrade `BashRegistry` from bare `pgid: Option<i32>` to track active foreground call state (`Idle` / `Running { call_id, pgid, transfer_tx }` / `Transferring` / `Transferred` / `Finishing`) keyed by `call_id`.
     - Inside `BashTool::run_foreground`: after spawning child (and creating `private_state_file`), register `Running { call_id, pgid, transfer_tx }` wrapped inside an RAII `ForegroundBashGuard` (whose `Drop` deterministically finishes registration and emits `ForegroundBashCleared { call_id }` on panic/abort/early error return unless transferred!) AND notify caller (`ForegroundBashSpawned`).
     - Select inside `BashTool` between child exit / deadline / foreground `cancel` / `transfer_rx`:
       - When `BashTool` naturally reaches exit/deadline/cancel FIRST: atomically switch `BashRegistry` `Running -> Finishing` before reaping/dropping `cancel` path so any concurrent transfer loses cleanly (`AlreadyFinishing`).
       - When `transfer_rx` arrives while `Running`: atomically switch `Running -> Transferring`, synchronously call `tasks.reserve_capacity()` -> if capacity full, roll state back to `Running`, reply `Err(CapacityFull)` on transfer oneshot, continue running foreground seamlessly!
       - If capacity reserved: mark `Transferred`, unlink foreground `cancel` from background waiter (foreground tool's `cancel.cancelled()` can NO LONGER trigger child kill!), keep explicit user `timeout` if set or else apply `Some(spawned_at + self.background_max_runtime)` (clearing only the implicit foreground 120s timer and replacing it with the 10h background max runtime cap), move `(child, stdout/stderr pipes, acc, bg_deadline, out_tx, output_pump_slot, private_state_file)` to background waiter via `tasks.register_reserved(...)`, reply `Ok(task_id)`, return `ToolRunResult` indicating background transfer (`apply_state_dump` skipped! `private_state_file` dropped only inside background waiter's post-reap cleanup!).
       - Record `CheckpointTaint::BackgroundTask` cleanly on transfer.
  2. In `crates/shell/src/session/{commands,actor,handle}.rs` and `crates/tandrio/src/session_ui_tests.rs`:
     - Expose `SessionCommand::{ListTasks, ReadTaskLogPage, KillSessionTask, BackgroundActiveBash}` and `SessionHandle` async methods (each wrapped in `SessionHandle`'s bounded receipt timeout helper so unresponsive peers fail loudly).
     - `KillSessionTask` routes through `tasks.kill_with_origin(id, StopOrigin::User).await` -> unified `TaskCompleted` -> UI + coordinator (marking user stop origin).
     - Add exhaustive match arms (`ListTasks` -> `Ok(Vec::new())`, `ReadTaskLogPage` / `KillSessionTask` / `BackgroundActiveBash` -> `Err("session shut down".into())`) across all 15 mock actor loops in `crates/tandrio/src/session_ui_tests.rs` so the workspace compiles cleanly.

- [ ] **Step 4: Run tests and workspace test compile check to verify pass**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: all `tools` and `shell` tests pass, and workspace test targets compile cleanly.

- [ ] **Step 5: Commit Task 11**
  ```bash
  git add crates/tools crates/shell crates/tandrio/src/session_ui_tests.rs
  git commit -m "tools,shell: add atomic foreground-to-background BashRegistry transfer and task APIs"
  ```

---

### Task 12: Tandrio — `/tasks` Overlay, Grouped Status, Bounded Paginated Viewer & Direct Stop

**Files:**
- Create: `crates/tandrio/src/tui/overlays/tasks.rs`
- Modify: `crates/tandrio/src/tui/overlays/mod.rs`
- Modify: `crates/tandrio/src/tui/slash.rs`
- Modify: `crates/tandrio/src/input.rs`
- Modify: `crates/tandrio/src/ui/{overlay.rs,input_event.rs,snapshots.rs}`
- Modify: `crates/tandrio/src/tui/app/{overlay_commands.rs,input.rs,chrome.rs}`
- Modify: `crates/tandrio/src/session_ui/{commands.rs,input.rs,event_loop.rs,overlay_build.rs}`

**Interfaces:**
- *Consumes:* `SessionHandle::{list_tasks, read_task_log_page, kill_task_from_ui}`, `tools::{TaskRecordSnapshot, TaskLogPage}`, `OverlayHost`, `ModalWindowState` (chrome framing & row painting, matching `overlays/rewind.rs` and `overlays/subagents.rs`).
- *Produces:*
  - `SlashCommand::Tasks` (`/tasks`) registered in `slash.rs` and `input.rs`
  - `OverlayKind::Tasks`, `OverlayOpen::Tasks { tasks: Vec<TaskRecordSnapshot> }`, `OverlayRefresh::Tasks { tasks: Vec<TaskRecordSnapshot> }`, and `OverlayRefresh::TaskLogPage(TaskLogPage)` driving two views inside `TasksState` (`List` grouped mode vs bounded `LogPage` paginated mode with `NextPage`/`PrevPage`, `Stop` action)
  - `InputEvent::{OpenTasks, TasksSelectPage { task_id, offset }, TasksKill { task_id }}` triggering live overlay refreshes on `TaskStarted`/`TaskCompleted` while panel is open.

- [ ] **Step 1: Write failing `/tasks` UI & interaction tests**
  In `crates/tandrio/src/tui/app/tests/modals.rs` and `crates/tandrio/src/session_ui_tests.rs`:
  - `slash_tasks_opens_grouped_tasks_panel_showing_running_draining_and_terminal`: verify `/tasks` parses, appears in slash autocomplete, opens `OverlayKind::Tasks`, groups tasks in order `Running -> Draining -> Terminal`, renders ID, description/command, elapsed duration, termination status, and log availability.
  - `tasks_panel_pages_bounded_output_and_kills_through_unified_path`: select task -> press `Enter` -> inspect paginated log (`read_task_log_page` next/prev offset); verify `j`/`k` and arrow keys navigate the list cleanly without accidentally killing; press stop shortcut (`x` / `s` / `Delete`) -> emits `InputEvent::TasksKill { task_id }` -> triggers unified kill path and updates panel live when `TaskCompleted` arrives without duplicating transcript completion lines.
  - `tasks_panel_reflects_session_isolation_only_showing_active_session_tasks`: verify active session panel never exposes or kills subagent tasks.

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio tasks --offline
  ```
  Expected: fail on missing `/tasks` command and overlay.

- [ ] **Step 3: Implement `/tasks` overlay & session_ui handlers**
  1. Register `/tasks` in `crates/tandrio/src/tui/slash.rs` and `crates/tandrio/src/input.rs` (`SlashCommand::Tasks`).
  2. Add `OverlayKind::Tasks`, `OverlayOpen::Tasks`, and `OverlayRefresh::{Tasks, TaskLogPage}` variants to `crates/tandrio/src/ui/{overlay,input_event}.rs`.
  3. Create `crates/tandrio/src/tui/overlays/tasks.rs` reusing `ModalWindowState` chrome/framing and row painting helpers (without `ModalListState` typing-to-search character interception, so it behaves cleanly like `overlays/rewind.rs` and `overlays/subagents.rs`: `Running`, `Draining`, `Completed/Terminated` grouped sections; detail/output view displaying one bounded `64 KiB` log page + `prev`/`next` page offsets + integrity note + **`x` / `s` / `Delete` stop shortcut** when running/draining, keeping `j`/`k`/Up/Down strictly for list navigation with zero search-input collision). Wire into `OverlayHost` (`overlays/mod.rs`), `overlay_commands.rs`, and `chrome.rs` action hints.
  4. Wire `/tasks` command & `InputEvent::{TasksSelectPage, TasksKill}` in `session_ui/{commands,input,event_loop,overlay_build}.rs`: refresh open `Tasks` panel automatically when `TaskStarted` / `TaskCompleted` arrives.

- [ ] **Step 4: Run `tandrio` `/tasks` tests to verify pass**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio modals --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio session_ui --offline
  ```
  Expected: pass cleanly.

- [ ] **Step 5: Commit Task 12**
  ```bash
  git add crates/tandrio
  git commit -m "tandrio: add /tasks overlay for grouped inspection, paginated output, and unified stop"
  ```

---

### Task 13: Tandrio — Strict 7-Condition `Ctrl+B` Background Transfer, Composer Hint & Phase 2 Full Verification

**Files:**
- Modify: `crates/tandrio/src/ui/{input_event.rs,session_view.rs}`
- Modify: `crates/tandrio/src/tui/app.rs`
- Modify: `crates/tandrio/src/tui/app/{composer_keys.rs,chrome.rs,input.rs,session_view.rs}`
- Modify: `crates/tandrio/src/session_ui/{commands.rs,input.rs,event_loop.rs}`
- Modify: `crates/shell/tests/background_tasks.rs`
- Modify: `crates/tandrio/src/tui/app/tests/{composer.rs,hints.rs,modals.rs}`

**Interfaces:**
- *Consumes:* `SessionEvent::{ForegroundBashSpawned, ForegroundBashCleared}`, `SessionHandle::background_active_bash`, `TuiView` focus/overlay/completion/queue-edit/subagent-view/input state.
- *Produces:*
  - `TuiView::can_ctrl_b_background(&self) -> bool`: true IFF ALL 7 conditions hold simultaneously:
    1. `!self.modal_overlay_open()` (and no active `self.permission.is_some()` overlay)
    2. `self.focus == Focus::Input` (NOT `Focus::Scrollback`)
    3. `!self.slash_card_open() && !self.mention_card_open()`
    4. `self.editing_queue.is_none()`
    5. `self.input.is_empty()`
    6. `self.subagent_view.is_none()`
    7. `self.active_spawned_foreground_bash_count == 1` (tracked via `ForegroundBashSpawned` / `ForegroundBashCleared`, strictly excluding `AwaitingPermission` pre-spawn phase and >1 concurrent foreground calls!).
  - `InputEvent::BackgroundActiveBash` handled in `session_ui/input.rs` displaying toast/system error if capacity full while keeping command alive.

- [ ] **Step 1: Write failing `Ctrl+B` precondition, hint & Phase 2 end-to-end tests**
  In `crates/tandrio/src/tui/app/tests/{composer.rs,hints.rs}` and `crates/shell/tests/background_tasks.rs`:
  - `ctrl_b_transfers_only_when_all_7_preconditions_hold_and_falls_back_to_cursor_left_otherwise`: test EVERY single failing condition (`Scrollback` focus, open modal, `/` card open, `@` card open, `editing_queue.is_some()`, non-empty input buffer, `SubagentTranscript` open, `AwaitingPermission` pre-spawn bash, `0` or `2` spawned bash calls, plus `Ctrl+Alt+B` / extra modifier keys) -> MUST fall back cleanly (`self.input.move_left()` / untouched subagent view) WITHOUT emitting `BackgroundActiveBash` and MUST NOT show `"Ctrl+B Background"` hint! When ALL 7 hold and exact `\u{0002}` (empty mods) or `Ctrl+b/B` (`modifiers == CONTROL`) arrives -> emits `InputEvent::BackgroundActiveBash` AND footer hint displays `"Ctrl+B Background"`.
  - `e2e_ctrl_b_transfers_live_bash_and_tasks_panel_inspects_and_kills`: end-to-end verification covering Spec §12 Phase 2: live `ctrl_b` transfers slow command (`sleep 600`), verifies no restart / no duplicate output / `private_state_file` cleanup only after kill, `/tasks` views paginated output and stops task cleanly through unified convergence.

- [ ] **Step 2: Run failing tests**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio composer --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio hints --offline
  ```
  Expected: fail on unconditional `move_left()` and missing `Ctrl+B Background` hint.

- [ ] **Step 3: Implement strict 7-condition `Ctrl+B` gating & hint**
  1. Propagate `ForegroundBashSpawned` / `ForegroundBashCleared` through `SessionView::apply_event` into `TuiView` (`active_spawned_foreground_bashes: BTreeSet<String>`, cleared on session switch/reset).
  2. Implement `TuiView::can_ctrl_b_background(&self) -> bool` checking all 7 conditions verbatim (note: when `subagent_view.is_some()` or a modal overlay is open, `handle_subagent_view_key` / modal dispatcher returns before `handle_input_key`, and even if `handle_input_key` is reached directly `can_ctrl_b_background()` strictly requires `!self.modal_overlay_open()` && `self.subagent_view.is_none()`).
  3. Update `crates/tandrio/src/tui/app/composer_keys.rs` (`handle_input_key(&mut self, key: KeyEvent) -> Option<InputEvent>`): BEFORE calling `if self.apply_readline_key(&key)` (note `apply_readline_key` returns `bool`, not `Option<InputEvent>`), match exact Ctrl+B (`(key.code == KeyCode::Char('\u{0002}') && key.modifiers.is_empty()) || (matches!(key.code, KeyCode::Char('b' | 'B')) && key.modifiers == KeyModifiers::CONTROL)` — excluding `Ctrl+Alt+B` / `SUPER`) and check `self.can_ctrl_b_background()`: if true, return `Some(InputEvent::BackgroundActiveBash)` without calling `apply_readline_key`; else fall through cleanly to `apply_readline_key` (`move_left()` preserved).
  4. Update `crates/tandrio/src/tui/app/chrome.rs` (`composer_action_hints`): append `"Ctrl+B Background"` iff `self.can_ctrl_b_background()`.
  5. Handle `InputEvent::BackgroundActiveBash` in `crates/tandrio/src/session_ui/input.rs` calling `self.handle.background_active_bash().await`: on capacity/race error (`CapacityFull` / `AlreadyFinishing`), show clear non-fatal notice and keep running state consistent.

- [ ] **Step 4: Run FULL Phase 1 + Phase 2 verification gate**
  Run sequentially:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p chat --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p agent --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline
  ```
  Expected: every crate test suite passes `0` failures.

- [ ] **Step 5: Commit Task 13**
  ```bash
  git add crates/shell crates/tandrio
  git commit -m "tandrio: add 7-condition Ctrl+B foreground transfer and finalize Phase 2 tests"
  ```

---

## Plan Self-Review Summary (Verified Against Spec §1–§12)

1. **Spec coverage:** Every requirement in §1–§12 is explicitly mapped: §3 invariants (`TaskStarted < TaskCompleted`, pre-armed `ToolOutputDelta`, single convergence, TUI independence) -> Tasks 2, 4, 6; §4 PGID zombie anchor (`std::process::Child`, `WNOWAIT` `EINTR` retry, `EPERM` Darwin / `rfind(')')` Linux `/proc`, active `Draining` vs `AlreadyExited` arbitration, natural exit descendant kill, `cleanup_unconfirmed`, non-blocking `try_send` drain & concurrent shutdown) -> Tasks 2, 3, 4, 8; §5 4-field `BashArgs` (`block_until_ms` without `background`/`is_background`), `DEFAULT_BACKGROUND_MAX_RUNTIME = 10h` background total runtime cap & timeout matrix -> Tasks 4, 11; §6 sidecar `.tasks/` logs, `64/256 MiB` atomic quotas, oldest-delivered eviction, slow-disk queue degradation, UTF-8 `64 KiB` `get_task_output` pagination, unconditional shutdown/delete `quiesce_for_delete`, sidecar-first deletion order -> Tasks 3, 4, 5, 6, 8; §7 `BackgroundTaskNotice` (`StoppedByUser`/`StoppedByModel`), `sampler`/`chat`/`compact`/`persist` coverage, `normalize_subagent_notices`, synthetic wake without fake `User`/`prompt_index` + synced `PromptQueueState`, user-first batch overflow, `Cancel` pause, `NoticeBook` dedup, TUI idempotent completion lines -> Tasks 1, 5, 7, 9; §8 workspace concurrency + `kill_task` `MutationLockKey::None`, `CheckpointTaint::BackgroundTask` non-blocking warn, branch `/rewind` discard (explicit `Option<u64>` pattern match + surviving `new_items` membership proof check, even at `>= 256`), prioritized compaction -> Tasks 5, 6, 7, 8, 9; §9 capacities `32`/`256`, filtered `64`-item pruning, `InterruptedOnRestart`, `SessionHandle` default receipt timeouts (`DEFAULT_HANDLE_RECEIPT_TIMEOUT` / `DEFAULT_HANDLE_CLEANUP_TIMEOUT`) -> Tasks 2, 3, 8, 11; §10 `/tasks` (`x`/`s`/`Delete` stop) & 7-condition `Ctrl+B` in `handle_input_key` + `ToolContext`/`ToolBridge` `call_id` plumbing + RAII guard + `private_state_file` transfer -> Tasks 11–13; §11 compat `shutdown()`, `/new`/`/resume`/`/clear` awaited shutdown, `headless -p` `shutdown_with_report()` & exit `0 -> 1` -> Tasks 8, 9; §12 tests -> Tasks 10, 13.
2. **Dependency order & step scan:** Strictly bottom-up (`protocol -> sampler / tools -> chat -> agent/shell -> tandrio`), every task builds and tests cleanly at its own commit without broken intermediate states (including workspace `--tests` compile gate in Tasks 1 & 2), every shell command uses `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target` and `--offline`.
3. **Cross-task type consistency:** `BackgroundTaskNotice*` (`StoppedByUser`, `StoppedByModel`), `TaskPhase`, `TerminationReason`, `ShutdownCleanupReport`, `SessionHandle::{shutdown, shutdown_with_report}`, `DeliveryProof`, `TaskLogPage`, `TaskRecordSnapshot`, `SessionEvent::{TaskStarted, TaskCompleted, BackgroundWakeStarted, ForegroundBashSpawned, ForegroundBashCleared}`, and `CheckpointTaint::BackgroundTask` names align identically across tasks.
4. **Proportion:** Concise signatures, state transitions, and contracts without speculative implementation bloat.
