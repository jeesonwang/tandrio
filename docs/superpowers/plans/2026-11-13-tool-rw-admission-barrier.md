# Tool Read-Write Admission Barrier, Reserve-Before-Spawn & Child Lock Isolation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Extend Tandrio's `FileOpLock` with 3-mode path-overlap RW admission barriers and synchronous reserve-before-spawn queueing, wire `read_file`/`grep`/`list_dir` into `StreamToolDispatcher` with abort-safe `is_mutating_slot` tracking plus external release of cancelled shared-read locks (`FileOpLockReleaser`), and isolate child session `FileOpLock` instances so parent tool locks never block subagents.

**Architecture:** `FileOpLock` in `crates/tools/src/file_op_lock.rs` implements three `WaitKind` modes (`SharedPath(String)`, `WritePath(String)`, `Exclusive`), component-boundary `paths_overlap` checks, and a two-phase `reserve_*` -> `PendingFileOpLock::wait().await` API backed by Drop-safe `WaiterTicket` cleanup. In `crates/shell/src/session/tool_calls.rs`, `MutationLockKey` maps `read_file` / `list_dir` / `grep` to `SharedPath` (with missing required path args mapped to `None` and missing/empty `grep.path` defaulting to normalized `cwd`), unknown builtin tools safely default to `Exclusive`, both early worker and `finish_batch` reserve synchronously before `tokio::spawn`, and `is_mutating_slot` ensures read-only calls stay abortable on cancellation. Because read tools do blocking sync IO that `abort()` cannot interrupt, every abort site for a `SharedPath` slot also calls `FileOpLockReleaser::release_if_active()` so a zombie blocked read never pins the lock. Finally, `crates/shell/src/subagents/factory.rs` and `crates/shell/src/host.rs` stop sharing the parent's `FileOpLock` with children and allocate `FileOpLock::new()` per child session.

**Tech Stack:** Rust, Tokio (`oneshot`, `tokio::spawn`, `tokio::select!`), `std::path::Path`, `tempfile`. No new crates.

**Spec:** [docs/superpowers/specs/2026-11-13-tool-rw-admission-barrier-design.md](file:///Users/wjs/work/ossp/tandrio/.worktrees/parallel-tool-calls/docs/superpowers/specs/2026-11-13-tool-rw-admission-barrier-design.md)

## Global Constraints

- Each parent and child session MUST own an independent `FileOpLock` instance (`ChildSessionFactory` allocates `FileOpLock::new()` per child session in `load_child_chat`), guaranteeing parent tool locks never block subagent tool execution.
- Within a session, subagent tools (`spawn_subagent`, `send_subagent_message`, `wait_subagent`, `interrupt_subagent`, `list_subagents`), `get_task_output`, `load_skill`, and `todo_write` MUST keep `MutationLockKey::None`; `read_file` / `list_dir` with missing required path arg map to `None`; all unknown/unlisted builtin tools MUST default to `Exclusive`.
- `is_mutating_slot(tool_name, lock_key)` MUST return `false` for `SharedPath(_)` and `None`, and `true` only for `todo_write`, `WritePath(_)`, and `Exclusive`, so cancelled read-only calls abort promptly both while queued and while running.
- Existing `FileOpLock::wait_for_path(&str)` and `FileOpLock::wait_for_exclusive()` signatures remain backward compatible (`wait_for_path` upgrades from exact equality to `paths_overlap` semantics).
- Every `PendingFileOpLock` returned by `reserve_*` MUST release both queued waiters and promoted active holders on `Drop` if dropped before `wait().await` returns `FileOpLockGuard`; `PendingFileOpLock::wait()` uses `unreachable!("PendingFileOpLock waiter dropped before activation")` if the internal `oneshot` closes unexpectedly.
- `FileOpLockReleaser::release_if_active()` MUST only remove an *active* holder (never a queued waiter — that would close its `tx` and trip the `unreachable!`), and MUST be idempotent with the later `release_id(id)` from guard drop (ids are monotonic, never reused).
- External release is ONLY for non-mutating `SharedPath` slots, and in `harvest_or_cancel` it MUST happen after `finish_once(index, cancelled)` so no post-release result is ever recorded. `WritePath` / `Exclusive` slots are never externally released.
- The `process_queue` send-failure branch is defensive and unreachable under current invariants; do not write a test for it.
- `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target` and `--offline` on every `cargo` command; never run `cargo test --workspace`.

## Review Focus

- **Parent/child lock isolation (Codex parity):** Parent `Exclusive` or `WritePath` locks must never block child session tools; `ChildSessionFactory::new` removes the shared `file_op_lock` parameter and creates `FileOpLock::new()` per child -> pinned in Task 3 (`child_slots_and_extensions_are_isolated`, `child_tools_are_not_blocked_by_parent_tool_lock`).
- **Sibling directory prefix false positive:** `SharedPath("/ws/src")` must conflict with `WritePath("/ws/src/main.rs")` (subdirectory) but run concurrently with `WritePath("/ws/src2/main.rs")` (sibling prefix) -> pinned in Task 1 (`directory_read_conflicts_with_nested_write_not_sibling_prefix`).
- **Deterministic queue tests & unpolled Drop cleanup:** Use `#[cfg(test)] PendingFileOpLock::is_ready()` instead of sleep-based guesswork; dropping queued, awakened-but-unpolled, or immediate `PendingFileOpLock` without `.wait()` must release tickets cleanly -> pinned in Task 1 (`dropping_pending_lock_without_waiting_unblocks_queue`).
- **Spawn-vs-poll inversion:** Synchronous `reserve_mutation_lock` before `tokio::spawn` ensures slot 0 acquires before slot 1 even if slot 1 is polled first -> pinned in Task 1 & Task 2 (`reserve_preserves_fifo_order_regardless_of_wait_poll_order`, `same_path_write_then_read_serializes_in_slot_order`).
- **Read-only cancellation both queued and in-flight:** `is_mutating_slot` returns `false` for `SharedPath(_)`, allowing both queued `read_file` cancellation and in-flight blocking `read_file` (FIFO) abort -> pinned in Task 2 (`cancel_queued_read_file_releases_lock`, `cancel_inflight_read_file_aborts_promptly_and_releases_lock`).
- **Zombie blocked read must not pin the lock:** after cancel/discard, the FIFO path lock must be re-acquirable BEFORE `unblock_fifo` -> pinned in Task 1 (`releaser_*`) and Task 2 (`cancel_inflight_read_file_aborts_promptly_and_releases_lock`, `stream_dispatcher_abort_discard_releases_inflight_read_lock`).
- **Safe builtin tool coverage:** Explicitly enumerate `None` builtin tools, default unknown builtins to `Exclusive`; the classification test guards against *performance* regressions (read-only/`None` tools falling into `Exclusive`), covering `ToolBridge::mvp()`'s 9 tools plus an explicit list of subagent tools and `load_skill` -> pinned in Task 2 (`mutation_lock_key_maps_all_tools_accurately`).

## File Map

| File | Responsibility |
| --- | --- |
| `crates/tools/src/file_op_lock.rs` | 3-mode `WaitKind` (`SharedPath`, `WritePath`, `Exclusive`), `paths_overlap`, ID-indexed `LockInner`, fair skipping `process_queue`, `PendingFileOpLock` & `reserve_*` / `is_ready` APIs, unit tests |
| `crates/tools/src/lib.rs` | Re-export `PendingFileOpLock` and `FileOpLockReleaser` alongside `FileOpLock` and `FileOpLockGuard` |
| `crates/shell/src/session/tool_calls.rs` | Update `MutationLockKey` (`SharedPath`, `WritePath`, `Exclusive`, `None`), map all builtin/MCP tools with safe default `Exclusive`, `is_mutating_slot`, `reserve_mutation_lock` before `tokio::spawn`, wire `FileOpLockReleaser` across `Slot` / `EarlyState::Running` / `running_handles` / abort sites, unit & batch concurrency/cancel tests |
| `crates/shell/src/subagents/factory.rs` | Remove shared `file_op_lock` field/param from `ChildSessionFactory`; pass `FileOpLock::new()` per child in `start` -> `load_child_chat` |
| `crates/shell/src/host.rs`, `crates/shell/src/subagents/manager_tests.rs`, `crates/shell/src/session/changes.rs`, `crates/shell/tests/subagents.rs` | Update `ChildSessionFactory::new` call sites, update `child_slots_and_extensions_are_isolated`, add `child_tools_are_not_blocked_by_parent_tool_lock` |

---

### Task 1: `FileOpLock` 3-Mode RW Barrier & Two-Phase Reservation

**Files:**
- Modify: `crates/tools/src/file_op_lock.rs`
- Modify: `crates/tools/src/lib.rs:35`

**Interfaces:**
- Consumes: `std::collections::{HashMap, VecDeque}`, `std::path::Path`, `tokio::sync::oneshot`.
- Produces:
  - `pub struct PendingFileOpLock` (re-exported as `tools::PendingFileOpLock`) with `pub async fn wait(self) -> FileOpLockGuard` and `#[cfg(test)] pub(crate) fn is_ready(&self) -> bool`
  - `FileOpLock::reserve_shared_path(&self, path: &str) -> PendingFileOpLock`
  - `FileOpLock::reserve_write_path(&self, path: &str) -> PendingFileOpLock`
  - `FileOpLock::reserve_exclusive(&self) -> PendingFileOpLock`
  - `FileOpLock::wait_for_shared_path(&self, path: &str) -> FileOpLockGuard`
  - `PendingFileOpLock::releaser(&self) -> FileOpLockReleaser`
  - `#[derive(Clone)] pub struct FileOpLockReleaser` (re-exported as `tools::FileOpLockReleaser`) with `pub fn release_if_active(&self)`
  - Preserved signatures: `FileOpLock::wait_for_path(&self, path: &str) -> FileOpLockGuard`, `FileOpLock::wait_for_exclusive(&self) -> FileOpLockGuard`

- [ ] **Step 1: Write the unit tests in `crates/tools/src/file_op_lock.rs`**

Append the 9 tests specified in Spec §6.1 to `mod tests` in `crates/tools/src/file_op_lock.rs`, using `PendingFileOpLock::is_ready()` for deterministic queue assertions:
1. `shared_reads_run_concurrently`: reserve two `reserve_shared_path("a.rs")` and one `reserve_shared_path("src")` (and/or `wait_for_shared_path` via `timeout`); assert `is_ready()` on all three and hold their `FileOpLockGuard`s simultaneously.
2. `shared_read_waits_behind_queued_writer_for_same_path`: acquire `g1 = mgr.wait_for_shared_path("a.rs").await`; synchronously reserve `p_writer = mgr.reserve_write_path("a.rs")` (`!p_writer.is_ready()`), then `p_reader2 = mgr.reserve_shared_path("a.rs")` (`!p_reader2.is_ready()`); spawn `p_writer.wait()` and `p_reader2.wait()` recording acquisition order, drop `g1`, await both, and assert `order == ["writer", "reader2"]`.
3. `disjoint_shared_read_and_write_run_concurrently_and_bypass_blocked_writer`: hold `wait_for_path("a.rs")`, reserve `p_blocked = mgr.reserve_write_path("a.rs")` (`!p_blocked.is_ready()`), then reserve `p_read_b = mgr.reserve_shared_path("b.rs")` and `p_write_c = mgr.reserve_write_path("c.rs")`; assert both `p_read_b.is_ready()` and `p_write_c.is_ready()` are `true` and acquire immediately while `"a.rs"` is still locked.
4. `directory_read_conflicts_with_nested_write_not_sibling_prefix`: hold `wait_for_shared_path("/ws/src")`; assert `p_sibling = mgr.reserve_write_path("/ws/src2/main.rs")` has `is_ready() == true` and acquires immediately, whereas `p_nested = mgr.reserve_write_path("/ws/src/main.rs")` has `is_ready() == false` and stays blocked until the `/ws/src` read guard is dropped.
5. `exclusive_acts_as_admission_barrier_around_reads_and_writes`: hold `wait_for_shared_path("a.rs")` and `wait_for_shared_path("b.rs")`, reserve `p_excl = mgr.reserve_exclusive()` (`!p_excl.is_ready()`), then reserve `p_after_read = mgr.reserve_shared_path("b.rs")` and `p_after_write = mgr.reserve_write_path("c.rs")` (both `!is_ready()` due to queued `Exclusive`); spawn waits recording stages, release initial readers, verify `Exclusive` runs before `p_after_read` and `p_after_write`, and both acquire after `Exclusive` drops.
6. `reserve_preserves_fifo_order_regardless_of_wait_poll_order`: hold `wait_for_path("a.rs")`, synchronously call `let p1 = mgr.reserve_write_path("a.rs")` then `let p2 = mgr.reserve_shared_path("a.rs")`; spawn `p2.wait()` first (recording `"second"`), yield (`tokio::task::yield_now().await` / 10ms), then spawn `p1.wait()` (recording `"first"`), drop the held guard, await both handles, and assert `order == ["first", "second"]`.
7. `dropping_pending_lock_without_waiting_unblocks_queue`: hold `wait_for_path("a.rs")`, reserve `p_unused = mgr.reserve_write_path("a.rs")` and `p_next = mgr.reserve_shared_path("a.rs")`; test both cases: (a) drop `p_unused` before dropping the held guard, and (b) drop the held guard first so `p_unused` is promoted/awakened inside `LockInner`, then drop `p_unused` without `.wait()`, and verify `p_next.wait()` acquires within 100ms; also cover immediate-ready `PendingFileOpLock` dropped without `.wait()`.
8. `releaser_releases_active_holder_and_late_guard_drop_is_noop`: `let p = mgr.reserve_shared_path("a.rs"); let r = p.releaser(); let g = p.wait().await;` then reserve `w1 = mgr.reserve_write_path("a.rs")` and `w2 = mgr.reserve_write_path("a.rs")` (both `!is_ready()`); spawn `w1.wait()` holding its guard until signalled; call `r.release_if_active()` and assert `w1` acquires within 100ms; then `drop(g)` and assert `timeout(50ms, w2.wait())` still times out (late `release_id` must not free `w1`); finally release `w1` and assert `w2` acquires.
9. `releaser_is_noop_for_queued_waiter`: hold `g = mgr.wait_for_path("a.rs").await`, reserve `p = mgr.reserve_shared_path("a.rs")` (`!p.is_ready()`), call `p.releaser().release_if_active()`, then `drop(g)` and assert `timeout(100ms, p.wait())` returns a guard (no panic, queue position kept).

- [ ] **Step 2: Run tests to verify failure**

Run:
```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline file_op_lock
```
Expected: FAIL with compile errors (`reserve_shared_path`, `reserve_write_path`, `reserve_exclusive`, `wait_for_shared_path`, `releaser` not found).

- [ ] **Step 3: Implement 3-mode barrier, `paths_overlap`, ID-indexed `LockInner`, and `PendingFileOpLock` in `crates/tools/src/file_op_lock.rs` and `crates/tools/src/lib.rs`**

1. Define `WaitKind` (`SharedPath(String)`, `WritePath(String)`, `Exclusive`), `paths_overlap(a: &str, b: &str) -> bool` using `Path::starts_with`, and symmetric `WaitKind::conflicts_with(&self, other: &WaitKind) -> bool`.
2. Refactor `LockInner` to track:
   - `active_path_readers: HashMap<u64, String>`
   - `active_writers: HashMap<u64, String>`
   - `exclusive_owner: Option<u64>`
   - `wait_queue: VecDeque<QueuedWaiter>`
   with helpers `activate(id, &kind)`, `deactivate(id, &kind)`, `conflicts_with_active(&kind) -> bool`, `release_id(id)`, and non-starving skipping `process_queue()`:
   ```rust
   fn process_queue(&mut self) {
       let mut i = 0;
       while i < self.wait_queue.len() {
           if self.exclusive_owner.is_some() {
               break;
           }
           let cand_kind = &self.wait_queue[i].kind;
           let blocked = self.conflicts_with_active(cand_kind)
               || self.wait_queue.range(..i).any(|ahead| ahead.kind.conflicts_with(cand_kind));
           if blocked {
               if matches!(cand_kind, WaitKind::Exclusive) {
                   break;
               }
               i += 1;
               continue;
           }
           let waiter = self.wait_queue.remove(i).expect("index in bounds");
           self.activate(waiter.id, &waiter.kind);
           if waiter.tx.send(()).is_err() {
               // Defensive only: unreachable under current invariants
               // (WaiterTicket::drop removes the waiter under this mutex first).
               self.deactivate(waiter.id, &waiter.kind);
               i = 0;
           }
       }
   }
   ```
3. Implement `PendingFileOpLock` wrapping `enum PendingState { Ready(Option<FileOpLockGuard>), Queued { ticket: WaiterTicket, rx: oneshot::Receiver<()> } }`:
   - `reserve_kind(&self, kind: WaitKind) -> PendingFileOpLock`: checks `inner.conflicts_with_active(&kind) || inner.wait_queue.iter().any(|w| w.kind.conflicts_with(&kind))`; activates immediately (`PendingState::Ready`) or pushes waiter and returns `PendingState::Queued { ticket: WaiterTicket { manager, id, disarmed: false }, rx }`.
   - `PendingFileOpLock::wait(self) -> FileOpLockGuard`: on `Ready`, takes and returns the guard; on `Queued`, awaits `rx`: if `Err(_)`, `unreachable!("PendingFileOpLock waiter dropped before activation")`, otherwise disarms `ticket` and returns `FileOpLockGuard`.
   - `#[cfg(test)] pub(crate) fn is_ready(&self) -> bool { matches!(self.state, PendingState::Ready(_)) }`.
   - Expose `reserve_shared_path`, `reserve_write_path`, `reserve_exclusive`, `wait_for_shared_path`, and delegate `wait_for_path` -> `self.reserve_write_path(path).wait().await`, `wait_for_exclusive` -> `self.reserve_exclusive().wait().await`.
   - `PendingFileOpLock::releaser(&self) -> FileOpLockReleaser { manager: Arc::clone(..), id }` (id is known in both `Ready` and `Queued` states).
   - `FileOpLockReleaser::release_if_active(&self)`: lock `LockInner`; if `id` is in `active_path_readers` / `active_writers` / `exclusive_owner`, remove it and call `process_queue()`; otherwise (queued or already released) do nothing. MUST NOT touch `wait_queue`.
4. Re-export `PendingFileOpLock` and `FileOpLockReleaser` in `crates/tools/src/lib.rs:35`:
   ```rust
   pub use file_op_lock::{FileOpLock, FileOpLockGuard, FileOpLockReleaser, PendingFileOpLock};
   ```

- [ ] **Step 4: Run tests to verify pass**

Run:
```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline file_op_lock
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --lib
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test subagents
```
Expected: PASS (0 failures).

- [ ] **Step 5: Commit**

```bash
git add crates/tools/src/file_op_lock.rs crates/tools/src/lib.rs
git commit -m "feat(tools): add 3-mode RW admission barrier, reserve-before-spawn and external releaser to FileOpLock"
```

---

### Task 2: Wire `MutationLockKey`, Reserve-Before-Spawn, `is_mutating_slot` & `FileOpLockReleaser` into `StreamToolDispatcher`

**Files:**
- Modify: `crates/shell/src/session/tool_calls.rs`

**Interfaces:**
- Consumes from Task 1: `tools::{FileOpLock, FileOpLockReleaser, PendingFileOpLock}` and `reserve_shared_path`, `reserve_write_path`, `reserve_exclusive`, `PendingFileOpLock::releaser`, `FileOpLockReleaser::release_if_active`.
- Produces (module-private in `tool_calls.rs`):
  - `MutationLockKey::{None, SharedPath(String), WritePath(String), Exclusive}` with `fn is_mutating(&self) -> bool`
  - `fn is_mutating_slot(tool_name: &str, lock_key: &MutationLockKey) -> bool`
  - `fn reserve_mutation_lock(lock: &tools::FileOpLock, key: &MutationLockKey) -> Option<PendingFileOpLock>`
  - `Slot { ..., lock_releaser: Option<FileOpLockReleaser> }` (`Drop` aborts handle & releases residual `lock_releaser`)
  - `EarlyState::Running { handle: JoinHandle<()>, lock_releaser: Option<FileOpLockReleaser> }`
  - `StreamToolDispatcher::running_handles: Arc<std::sync::Mutex<Vec<(tokio::task::AbortHandle, Option<FileOpLockReleaser>)>>>`
  - `execute_prepared(ctx, prepared, pending_lock: Option<PendingFileOpLock>, cancel, tools) -> ExecutedCall`

- [ ] **Step 1: Write unit, batch concurrency & external-release cancel tests in `crates/shell/src/session/tool_calls.rs`**

Add a `turn_ctx_with_events` test helper returning `(TurnCtx, ChatStateHandle, SessionEventReceiver)` alongside `turn_ctx`, and add 8 tests in `mod tests` of `crates/shell/src/session/tool_calls.rs`:
1. `mutation_lock_key_maps_all_tools_accurately`:
   - Verify `mutation_lock_key` outputs and `is_mutating_slot(name, &key)`:
     - `read_file` (`{"target_file":"src/a.rs"}`) -> `SharedPath(norm/ws/src/a.rs)`, `is_mutating_slot == false`; missing/empty `target_file` -> `None`, `is_mutating_slot == false`
     - `list_dir` (`{"target_directory":"src"}`) -> `SharedPath(norm/ws/src)`, `is_mutating_slot == false`; missing/empty `target_directory` -> `None`, `is_mutating_slot == false`
     - `grep` (`{"pattern":"x","path":"src"}`) -> `SharedPath(norm/ws/src)`, `is_mutating_slot == false`; omitted `path` or `""` -> `SharedPath(norm/ws)`
     - `write_file` (`path`) and `search_replace` (`file_path` / `path`) -> `WritePath(...)`, `is_mutating_slot == true`; missing path -> `Exclusive`
     - `bash`, `kill_task`, MCP tool, and a synthetic unknown builtin tool -> `Exclusive`, `is_mutating_slot == true`
     - `todo_write` -> `None`, `is_mutating_slot == true`
     - `load_skill`, `get_task_output`, `spawn_subagent`, `send_subagent_message`, `wait_subagent`, `interrupt_subagent`, `list_subagents` -> `None`, `is_mutating_slot == false`
   - Iterate `ToolBridge::mvp().tool_definitions()` (its 9 core tools: `read_file`, `list_dir`, `grep`, `write_file`, `search_replace`, `bash`, `get_task_output`, `kill_task`, `todo_write`) PLUS an explicit companion list covering tools registered outside `mvp()` (the 5 subagent tools registered via `register_subagents` and `load_skill` registered by the skill catalog), asserting all hit explicit expected classifications rather than `_ => Exclusive`. *(Note: unknown builtins safely default to `Exclusive`, so this test guards against performance regressions where a read-only/`None` builtin accidentally falls into `Exclusive`.)*
2. `same_path_write_then_read_serializes_in_slot_order`:
   Write initial `"OLD"` to `a.txt`; call `execute_tool_calls` with `[write_file("a.txt", "NEW"), read_file("a.txt")]` across 5 iterations to stress Tokio task scheduling; assert `read_file` ALWAYS observes `"NEW"`.
3. `read_write_read_same_path_observes_sequential_versions`:
   Write initial `"V1"` to `a.txt`; call `execute_tool_calls` with `[read_file("a.txt"), write_file("a.txt", "V2"), read_file("a.txt")]`; assert slot 0 result contains `"V1"` and slot 2 result contains `"V2"`.
4. `disjoint_write_and_read_run_concurrently`:
   Use `turn_ctx_with_events`; acquire `let _guard = ctx.bridge.file_op_lock().wait_for_path(&norm_a).await;`; spawn `run_tool_calls([write_file(id="c1", "a.txt", "A"), read_file(id="c2", "b.txt")], ...)` in background; poll `event_rx.recv()` under 500ms timeout asserting `SessionEvent::ToolFinished { id, .. }` with `id == "c2"` arrives **before** `_guard` is dropped, then drop `_guard` and await the batch handle.
5. `bash_serializes_subsequent_read_file`:
   Write `"INIT"` to `a.txt`; call `execute_tool_calls` with `[bash("sleep 0.08 && printf AFTER_BASH > a.txt"), read_file("a.txt")]`; assert `read_file` observes `"AFTER_BASH"`.
6. `cancel_queued_read_file_releases_lock`:
   Hold `let guard = ctx.bridge.file_op_lock().wait_for_path(&norm_a).await`; launch `execute_tool_calls([read_file("a.txt")])` in background, wait 50ms so `read_file` queues on `FileOpLock`, trigger `cancel.cancel()`, assert batch finishes within 500ms, drop `guard`, and assert `wait_for_path(&norm_a)` re-acquires within 100ms without leaked reader lock.
7. `cancel_inflight_read_file_aborts_promptly_and_releases_lock` (`#[cfg(unix)]`, **MUST** use `#[tokio::test(flavor = "multi_thread", worker_threads = 4)]` so the blocked sync FIFO open does not starve the runtime):
   Create a named pipe via `mkfifo(&fifo_path)`; launch `execute_tool_calls([read_file(target_file: fifo_path)])` in background; wait until `SessionEvent::ToolStarted` arrives on `event_rx` (proving `SharedPath(fifo_path)` is acquired and `read_file` is blocked inside sync `open`); trigger `cancel.cancel()`, assert `execute_tool_calls` finishes promptly within 500ms; **BEFORE calling `unblock_fifo`**, assert `timeout(200ms, ctx.bridge.file_op_lock().wait_for_path(&norm_fifo))` succeeds (proving external `FileOpLockReleaser` released the lock from under the zombie blocked thread); finally call `unblock_fifo(&fifo_path)` for cleanup.
8. `stream_dispatcher_abort_discard_releases_inflight_read_lock` (`#[cfg(unix)]`, `#[tokio::test(flavor = "multi_thread", worker_threads = 4)]`):
   Create `StreamToolDispatcher::new`, push `read_file(target_file: fifo_path)`, wait for `SessionEvent::ToolStarted`, call `dispatcher.abort_discard().await`; **BEFORE calling `unblock_fifo`**, assert `timeout(200ms, ctx.bridge.file_op_lock().wait_for_path(&norm_fifo))` succeeds; finally call `unblock_fifo(&fifo_path)` for cleanup.

- [ ] **Step 2: Run tests to verify compilation failure (TDD red phase)**

Run:
```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline mutation_lock_key_maps_all_tools_accurately
```
Expected: FAIL with compile errors (`SharedPath`, `WritePath`, `is_mutating_slot` not found). *(Note: because concurrency races like #2/#3/#5 might occasionally pass under favorable Tokio scheduling in old code, compilation failure of the new symbols serves as the deterministic TDD red step.)*

- [ ] **Step 3: Implement `MutationLockKey`, `is_mutating_slot`, `reserve_mutation_lock`, `FileOpLockReleaser` abort wiring & early/batch reserve-before-spawn in `crates/shell/src/session/tool_calls.rs`**

1. Import `FileOpLockReleaser` and `PendingFileOpLock` from `tools` at top of `crates/shell/src/session/tool_calls.rs`.
2. Update `MutationLockKey` (`#[derive(Debug, PartialEq, Eq)]`):
   ```rust
   #[derive(Debug, PartialEq, Eq)]
   enum MutationLockKey {
       None,
       SharedPath(String),
       WritePath(String),
       Exclusive,
   }

   impl MutationLockKey {
       fn is_mutating(&self) -> bool {
           matches!(self, Self::WritePath(_) | Self::Exclusive)
       }
   }

   fn is_mutating_slot(tool_name: &str, lock_key: &MutationLockKey) -> bool {
       tool_name == "todo_write" || lock_key.is_mutating()
   }
   ```
3. Update `mutation_lock_key` and path extraction helpers:
   - `"read_file"` -> `lock_shared_path_key(cwd, args, &["target_file"])` (missing or empty -> `MutationLockKey::None`)
   - `"list_dir"` -> `lock_shared_path_key(cwd, args, &["target_directory"])` (missing or empty -> `MutationLockKey::None`)
   - `"grep"` -> extract optional `"path"` string: if `Some(raw)` non-empty -> `normalize_path(resolve_path(cwd, raw))`, else `normalize_path(cwd.to_path_buf())` -> `MutationLockKey::SharedPath(...)`
   - `"write_file"` -> `lock_write_path_key(cwd, args, &["path"])` (missing or empty -> `Exclusive`)
   - `"search_replace"` -> `lock_write_path_key(cwd, args, &["file_path", "path"])` (missing or empty -> `Exclusive`)
   - `"todo_write" | "load_skill" | "get_task_output" | "spawn_subagent" | "send_subagent_message" | "wait_subagent" | "interrupt_subagent" | "list_subagents"` -> `MutationLockKey::None`
   - `"bash" | "kill_task" | _` and `ToolOrigin::Mcp { .. }` -> `MutationLockKey::Exclusive`.
4. Add `reserve_mutation_lock(lock: &tools::FileOpLock, key: &MutationLockKey) -> Option<PendingFileOpLock>`.
5. Update `Slot`, `EarlyState`, and `StreamToolDispatcher` to carry `Option<FileOpLockReleaser>` for non-mutating slots ONLY:
   - `Slot`: add `lock_releaser: Option<FileOpLockReleaser>` (`None` in `Slot::pending`). In `impl Drop for Slot`, after `handle.abort()`, call `if let Some(releaser) = self.lock_releaser.take() { releaser.release_if_active(); }`.
   - `EarlyState::Running { handle: JoinHandle<()>, lock_releaser: Option<FileOpLockReleaser> }`
   - `StreamToolDispatcher::running_handles`: `Arc<std::sync::Mutex<Vec<(tokio::task::AbortHandle, Option<FileOpLockReleaser>)>>>`
6. In **Early Worker** (`StreamToolDispatcher::new`) and **`finish_batch`**:
   - Synchronously before `tokio::spawn`:
     - `let mutating = is_mutating_slot(&prepared.call.name, &prepared.lock_key);` (and `ordered_todo` in `finish_batch`)
     - `let pending_lock = reserve_mutation_lock(..., &prepared.lock_key);`
     - `let lock_releaser = (!mutating).then(|| pending_lock.as_ref().map(PendingFileOpLock::releaser)).flatten();` (MUST stay `None` for mutating tools).
   - Move `pending_lock` into `execute_prepared`; push `(handle.abort_handle(), lock_releaser.clone())` into `running_handles`; store `lock_releaser` in `EarlyState::Running` or `coord.slots[index].lock_releaser`.
   - In `finish_batch`:
     - When `EarlyState::Running { handle, lock_releaser }` reconciles into `coord.slots[index]`, keep `mutating = false`, set `coord.slots[index].lock_releaser = lock_releaser`, and `coord.slots[index].handle = Some(handle)`.
     - For early calls dropped from `final_calls`, after `handle.abort()`, call `if let Some(releaser) = lock_releaser.take() { releaser.release_if_active(); }`.
7. Wire release after abort in `abort_discard` and `Coordinator::harvest_or_cancel`:
   - `abort_discard`: iterate `(abort_handle, releaser)` in `running_handles.drain(..)`, call `abort_handle.abort()` then `if let Some(r) = releaser { r.release_if_active(); }`.
   - `Coordinator::harvest_or_cancel` (non-mutating branch): after `handle.abort()`, inside `tokio::select!`'s `_ = std::future::ready(())` arm, **first** call `self.finish_once(index, executed)`, **then** `if let Some(r) = self.slots[index].lock_releaser.take() { r.release_if_active(); }`. (Order guarantees any late result is ignored once the lock is released.)
8. Update `execute_prepared` signature to accept `pending_lock: Option<PendingFileOpLock>` and replace the old `match &prepared.lock_key` wait block with:
   ```rust
   let _lock = match pending_lock {
       Some(pending) => tokio::select! {
           _ = cancel.cancelled() => return cancelled_execution(&name, &prepared.origin, &prepared.args),
           guard = pending.wait() => Some(guard),
       },
       None => None,
   };
   ```

- [ ] **Step 4: Run targeted `tool_calls` tests to verify pass**

Run:
```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline tool_calls::tests
```
Expected: PASS (0 failures).

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/session/tool_calls.rs
git commit -m "feat(shell): enforce RW admission barrier, reserve-before-spawn and read-lock release on abort"
```

---

### Task 3: Isolate Child Session `FileOpLock` from Parent Session

**Files:**
- Modify: `crates/shell/src/subagents/factory.rs`
- Modify: `crates/shell/src/host.rs:766-771`
- Modify: `crates/shell/src/subagents/manager_tests.rs:53-58`
- Modify: `crates/shell/src/session/changes.rs:3338-3345`
- Modify: `crates/shell/tests/subagents.rs`

**Interfaces:**
- Modifies: `ChildSessionFactory::new(permission: Arc<dyn PermissionHandle>, sessions_dir: PathBuf) -> Self` (removes shared `file_op_lock: FileOpLock` parameter).
- Allocates `FileOpLock::new()` per child session inside `ChildSessionFactory::start` when calling `load_child_chat`.

- [ ] **Step 1: Update `child_slots_and_extensions_are_isolated` and write `child_tools_are_not_blocked_by_parent_tool_lock` in `crates/shell/tests/subagents.rs`**

1. In `crates/shell/tests/subagents.rs`, update `child_slots_and_extensions_are_isolated`:
   - Replace `assert!(FileOpLock::ptr_eq(&lock, &empty_child.file_op_lock().expect("child lock")));` with:
     ```rust
     let empty_child_lock = empty_child.file_op_lock().expect("child lock");
     assert!(!FileOpLock::ptr_eq(&lock, &empty_child_lock));
     ```
   - Also assert `!FileOpLock::ptr_eq(&empty_child_lock, &busy_child.file_op_lock().expect("busy child lock"))`.
2. Add deterministic lock-level test `child_tools_are_not_blocked_by_parent_tool_lock`:
   - Spawn a parent session (`AgentHost::new_session_with_handles`) with a known `FileOpLock`, and create a `ChildSessionFactory` using the **current** signature first (so Step 2 compiles and hits the real blocking failure).
   - Acquire `let _parent_excl = parent.file_op_lock().unwrap().wait_for_exclusive().await;` (simulating a long-running `bash` or exclusive tool on the parent).
   - Create a child session via `factory.create(plain_child_config(...))` and assert both `tokio::time::timeout(Duration::from_millis(100), child.file_op_lock().unwrap().wait_for_exclusive())` and `wait_for_path("child.txt")` succeed immediately **while `_parent_excl` is held**. (Because `StreamToolDispatcher` only locks `ctx.bridge.file_op_lock()`, unblocked lock acquisition proves parent locks never block child tools.)

- [ ] **Step 2: Run targeted subagent test to verify failure**

Run:
```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test subagents child_tools_are_not_blocked_by_parent_tool_lock
```
Expected: FAIL (`Elapsed` timeout inside `timeout(100ms, ...)` because child currently shares the parent's `FileOpLock` held exclusively by `_parent_excl`).

- [ ] **Step 3: Remove shared `file_op_lock` from `ChildSessionFactory` and update call sites**

1. In `crates/shell/src/subagents/factory.rs`:
   - Remove `file_op_lock: FileOpLock` field from `ChildSessionFactory` and from `ChildSessionFactory::new(permission: Arc<dyn PermissionHandle>, sessions_dir: PathBuf) -> Self`.
   - In `ChildSessionFactory::start`, pass `FileOpLock::new()` to `load_child_chat(&config, session_path, FileOpLock::new(), reload).await?`.
2. Update `ChildSessionFactory::new` call sites (including the new `child_tools_are_not_blocked_by_parent_tool_lock` test) to match the 2-argument signature:
   - `crates/shell/src/host.rs:769-770` (remove `let lock = handle.file_op_lock().unwrap_or_default();` and `lock` arg)
   - `crates/shell/src/subagents/manager_tests.rs:54-58`
   - `crates/shell/src/session/changes.rs:3339-3344`
   - `crates/shell/tests/subagents.rs` lines ~1042, ~1135, ~1999, ~2558 (search `ChildSessionFactory::new` in that file to ensure all call sites are updated).

- [ ] **Step 4: Run `subagents` and cross-crate regression checks**

Run:
```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test subagents
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline tool_calls::tests
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline subagents::manager_tests
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline changes::tests
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --lib
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test subagents
```
Expected: PASS (0 failures).

Also run `turn_loop` tests (outside sandbox if `wiremock` requires loopback port bind):
```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline turn_loop
```
Expected: PASS (0 failures).

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/subagents/factory.rs crates/shell/src/host.rs crates/shell/src/subagents/manager_tests.rs crates/shell/src/session/changes.rs crates/shell/tests/subagents.rs
git commit -m "feat(shell): isolate child session FileOpLock from parent session"
```
