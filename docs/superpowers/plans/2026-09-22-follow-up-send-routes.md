# Follow-up send routes Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** While a turn is running, an empty composer Enter or Ctrl+Enter / Ctrl+O send-nows the queue head. A new steer message inserts after the steer/steering prefix and never in front of a leased row. The focused queue list no longer steers the selected row, and its footer drops `Ctrl+Enter`.

**Architecture:** `enqueue_prompt` inserts a `SteerCurrent` prompt by index. Empty-composer send-now is `QueueSendNow` of the head id the UI already has; the actor's send-now path stays as it is, including Skill rows and lease gating. Focused-list Ctrl+Enter / Ctrl+O return before bare Enter. In-place edit Ctrl+Enter still saves and `QueueSteer`s that same row in place.

**Tech Stack:** Rust `shell` session actor + `nanobuild` TUI / session_ui. No new crates.

**Spec:** [2026-09-19-follow-up-queue-steer-design.md](../specs/2026-09-19-follow-up-queue-steer-design.md) revision dated 2026-09-22 (§2.1–§2.4, §4.3–§4.4, §7). Do not re-implement the already-landed queue/steer system in [2026-09-19-follow-up-queue-steer.md](2026-09-19-follow-up-queue-steer.md).

## Global Constraints

- Empty composer means `trim` is empty. A turn is running when `running_key` / `transcript.running_prompt_id()` is `Some`.
- Empty Enter and empty Ctrl+Enter / Ctrl+O send-now the head only when the composer owns the key: queue list unfocused, not in `e` edit, and no permission card, slash card, mention card, or other modal already consumed the key.
- No running turn, or an empty queue: empty Enter / empty Ctrl+Enter do not send and do not `QueueSteer`.
- Focused list: Enter remains `QueueSendNow` of the selected id. Ctrl+Enter and Ctrl+O are `None`, intercepted before bare Enter so they are not Send now.
- Edit session: empty Enter stays a noop. Non-empty Enter still `QueueEdit { drain: true }`. Ctrl+Enter / Ctrl+O while `running_prompt_id` is `Some` still `QueueEdit` then `QueueSteer` of that same id, and the row does not move.
- New `SteerCurrent` insert index is the later of: the first row with `lease_id == None && inject_target == None`, or one past the last leased row. No plain row means the end. `inject_target == None` (including a rejected steer and every `SkillPrompt`) stays `push_back`.
- Do not change `QueueSendNow`, lease settlement, safe-point injection, or `/steer` persistence.
- One cargo invocation per step, at most one test filter. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. Never `cargo test --workspace`. Never `cargo test --bin nanobuild`. Never `cargo test -p nanobuild --test session_ui_tests`.
- If cargo reports a stale `shell` rlib, touch `crates/shell/src/session/actor.rs` and rerun the same command with `CARGO_INCREMENTAL=0`. Do not commit that touch.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer. Do not stage this plan in an implementation commit.

## File map

| File | Responsibility |
| --- | --- |
| `crates/shell/src/session/actor.rs` | `SteerCurrent` insert index inside `enqueue_prompt` |
| `crates/shell/tests/turn_loop.rs` | deque order for the three insert cases, plus skill still at the tail |
| `crates/nanobuild/src/tui/app.rs` | empty Enter emits `QueueSendNow` of the head; gates |
| `crates/nanobuild/src/tui/overlays/queue.rs` | focused Ctrl+Enter / Ctrl+O return `None` |
| `crates/nanobuild/src/tui/overlays/mod.rs` | `QUEUE_FOOTER_HINT` / `QUEUE_FOOTER_COMPACT` |
| `crates/nanobuild/src/session_ui/input.rs` | empty `SteerSubmit` calls `queue_send_now` on the head |
| `crates/nanobuild/src/tui/slash.rs` | Help keyboard lines |
| `crates/nanobuild/src/session_ui_tests.rs` | empty `SteerSubmit` command |
| `README.md`, `README.zh-CN.md` | mid-turn Enter / Ctrl+Enter / queue-list sentence |

---

### Task 1: Insert a new steer after the prefix

**Files:** `crates/shell/src/session/actor.rs`, `crates/shell/tests/turn_loop.rs`

**Interfaces:**
- `enqueue_prompt` with `inject_target: Some` inserts at `steer_insert_index`.
- `steer_insert_index`: `first_plain.unwrap_or(len).max(last_leased.map(|i| i + 1).unwrap_or(0))`.

- [ ] **Step 1: Write the failing order tests** in `turn_loop.rs`, next to `queue_steer_binds_to_running_turn_without_starting`. Drive them with `SessionCommand::Prompt { route: SteerCurrent { expected_target } }` while a turn is running. Assert `PromptQueueState` order:
  - queued `[A inject, B plain, C plain]`, then D steer → `[A, D, B, C]`
  - queued `[B plain, A leased]` (lease A first), then D steer → `[B, A, D]`
  - queued `[A inject, B plain, C inject]`, none leased, then D steer → `[A, D, B, C]`
  - `SkillPrompt` while steer would have applied → still the last row, `inject == false`

- [ ] **Step 2: Run**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop steer_insert_ -- --test-threads=1
```

Expected: fail because every prompt is `push_back`.

- [ ] **Step 3: Implement** `steer_insert_index` and use it only when `inject_target.is_some()`.

- [ ] **Step 4: Re-run the same command.** Expected: pass.

- [ ] **Step 5: Commit** `feat(shell): insert steered prompts after the steer prefix`

---

### Task 2: Empty composer send-now, list Ctrl+Enter noop, footer

**Files:** `crates/nanobuild/src/tui/app.rs`, `crates/nanobuild/src/tui/overlays/queue.rs`, `crates/nanobuild/src/tui/overlays/mod.rs`, `crates/nanobuild/src/session_ui/input.rs`, `crates/nanobuild/src/session_ui_tests.rs`

**Interfaces:**
- Composer Enter, trim-empty, `running_prompt_id` set, `queued` non-empty, not editing, slash card and mention card closed: `InputEvent::QueueSendNow(head.prompt_id)`. Otherwise keep today's empty-Enter noop.
- `InputEvent::SteerSubmit` with trim-empty text: if `running_key` is `Some` and `queue.queued` has a head, `queue_send_now(head)`. Do not send `QueueSteer`. No running key or no head: no command.
- `queue::handle_key`: Ctrl+Enter and Ctrl+O return `None` before the Enter arm. Do not call `steer_selected`.

- [ ] **Step 1: Rewrite** `queue_pane_ctrl_enter_is_queue_steer_not_send_now` and `queue_pane_ctrl_o_is_queue_steer` so both events are `None`, the pane stays open, and neither is `QueueSendNow` or `QueueSteer`.

- [ ] **Step 2: Add TUI tests** in `app.rs`:
  - running + two queued + unfocused + empty Enter → `QueueSendNow` of the head id, not of the selected id
  - same setup, whitespace-only composer, same head id
  - idle (no `running_prompt_id`) + queued + empty Enter → `None`
  - editing + empty Enter → `None` (existing edit noop)
  - `editing` + non-empty Ctrl+Enter while running still `QueueEdit` then the session_ui test below still emits `QueueSteer`

- [ ] **Step 3: Add** `steer_submit_empty_sends_head_now` in `session_ui_tests.rs`. Seed `running_key` and one queued row. `SteerSubmit` after `set_input("")` and after `set_input("   ")` each send `QueueSendNow` of that id, never `QueueSteer`. With an empty queue, `SteerSubmit` of `"   "` still sends nothing (`steer_submit_parses_input_instead_of_raw_inject` keeps that assertion).

- [ ] **Step 4: Run**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue_pane_ctrl_ -- --test-threads=1
```

Expected: fail on the old `QueueSteer` assertion.

- [ ] **Step 5: Implement** the three key paths. Update footer constants:

```text
↑/↓ · j/k reorder · e edit · d delete · Enter send now · Esc back
Enter send · Esc back · ↑↓ · j/k · e · d
```

Update any lib test that still requires the footer to contain `Ctrl+Enter`.

- [ ] **Step 6: Run**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib queue_pane_ctrl_ -- --test-threads=1
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib empty_enter_send_now -- --test-threads=1
```

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib steer_submit_ -- --test-threads=1
```

Expected: pass. `edit_ctrl_enter_steers_when_busy` still passes; do not change that test's expectation.

- [ ] **Step 7: Commit** `feat(tui): send-now the queue head from an empty composer`

---

### Task 3: Help and README

**Files:** `crates/nanobuild/src/tui/slash.rs`, `README.md`, `README.zh-CN.md`

- [ ] **Step 1: Update** the Help rows and `slash.rs` assertions:
  - Enter: `submit; queue or steer while turn running; empty sends queue head now`
  - Ctrl+Enter / Ctrl+O: `steer into current turn; empty sends queue head now`

- [ ] **Step 2: Update** the mid-turn sentence in both READMEs. Say: text Enter queues (or steers when `/steer` is on) and does not draw a user bubble; text Ctrl+Enter / Ctrl+O injects; empty Enter / Ctrl+Enter while a turn is running send-nows the queue head; `/queue` or empty ↑ reviews (`e` / `d` / `j` / `k` / Enter send now). Do not say the pane Ctrl+Enter steers the selected row.

- [ ] **Step 3: Run**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib help_modal_sections_split_keyboard_and_commands -- --test-threads=1
```

Expected: pass.

- [ ] **Step 4: Commit** `docs: describe empty-composer send-now and drop list steer`
