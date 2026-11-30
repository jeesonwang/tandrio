# `/fork` Command & Git Worktree Fork Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Implement the `/fork [--worktree | --no-worktree] [title]` slash command across shared parsing (`shell`), interactive TUI (`tandrio`, including optional clean detached Git worktree creation and 2-choice picker), and ACP (`acp`, guiding clients to native `session/fork`).

**Architecture:** Reuse Tandrio's existing transactional fork engine (`SessionHandle::fork_history` + `chat::SessionTransactions`) and async session replacement state machine (`SessionReplacePhase`), adding a focused `worktree` module modeled on `codex-worktree` (detached HEAD under `<storage_root>/.tandrio/worktrees/<bucket>/<repo>`) and a lightweight 2-row `OverlayOpen::Fork` picker card modeled on `overlays/effort.rs`.

**Tech Stack:** Rust 2021 workspace (`crates/shell`, `crates/chat`, `crates/tandrio`, `crates/acp`), `tokio`, `ratatui`, `crossterm`, `git` CLI via `std::process::Command` in `tokio::task::spawn_blocking`.

**Spec:** `docs/superpowers/specs/2026-11-30-fork-command-design.md`

---

## Global Constraints
- Shared command syntax: `/fork [--worktree | --no-worktree] [title]`; `FORK_USAGE = "/fork [--worktree | --no-worktree] [title]"`.
- Never cancel, mutate, or delete the source session (`abandon_path` is always `None`; busy turns/compactions/rewinds/background tasks reject `/fork`).
- Never bypass `SessionTransactions` / `SessionHandle::fork_history` in TUI.
- Always acknowledge `SessionEvent::ForkBarrier { done }` in `crates/tandrio/src/session_ui/event_loop.rs` so `fork_history` never hits its 30s barrier timeout.
- Derive `SessionStorageLayout` from `handle.session_path()` (`<root>/.tandrio/sessions/<hash>/<id>.jsonl` -> `root`) and place managed worktrees under `<root>/.tandrio/worktrees/<8-hex-bucket>/<repo-name>` so tests with temp storage never touch `$HOME`.
- Initialize an empty `Ready` `ChangesLedger` (`.changes.json`) for the forked session before opening it via `resume_path: Some(forked.path)` so `ChangesLedger::open_resume` does not enter permanent `unavailable`.
- Re-resolve raw `AppConfig.writable_roots` against `target_cwd` when opening a session in a new worktree `cwd`.
- In ACP, `/fork` replies `"use session/fork to fork this session"` (consistent with `/steer`).
- Respond to the user in Chinese (per user global rule).

## Review Focus (Must Be Pinned by Tests)
1. `SessionEvent::ForkBarrier` acknowledgement inside the TUI `select!` loop (prevents 30s deadlock on real `AgentHost` fork). -> Task 5 test.
2. Forked session `ChangesLedger` opens as `Ready` (not `unavailable`) and tracks subsequent edits. -> Task 1 & Task 5 tests.
3. Worktree rollback when `fork_history` fails before committing (no orphan worktree directory or git worktree registration left behind). -> Task 2 & Task 5 tests.
4. Source session preservation + rejection when background bash tasks are running/undelivered or session is empty/busy. -> Task 5 tests.
5. Relative `writable_roots` re-resolved against `worktree_cwd` (no leak of source repo write root) + `TuiView::set_header` clearing `@` mention cache. -> Task 3 & Task 4 tests.

---

## Tasks

### Task 0: Save Design Doc & Plan
**Files:**
- Create: `docs/superpowers/specs/2026-11-30-fork-command-design.md`
- Create: `docs/superpowers/plans/2026-11-30-fork-command.md`

- [x] Write the approved `/fork` design document to `docs/superpowers/specs/2026-11-30-fork-command-design.md`.
- [x] Write this implementation plan to `docs/superpowers/plans/2026-11-30-fork-command.md`.

---

### Task 1: Shared `/fork` Parser, `ChangesLedger` Fork Helper, and ACP `/fork` Handler
**Files:**
- Modify: `crates/shell/src/slash_commands.rs`
- Modify: `crates/shell/src/session/changes.rs`
- Modify: `crates/shell/src/session/mod.rs`
- Modify: `crates/shell/src/lib.rs`
- Modify: `crates/tandrio/src/input.rs`
- Modify: `crates/acp/src/commands.rs`
- Test: `crates/shell/src/slash_commands.rs`, `crates/shell/src/session/changes.rs`, `crates/tandrio/src/input.rs`, `crates/acp/tests/commands.rs`

**Interfaces:**
- Produces:
  - `shell::slash_commands::SlashCommand::Fork { worktree: Option<bool>, title: Option<String> }`
  - `shell::slash_commands::FORK_USAGE: &str = "/fork [--worktree | --no-worktree] [title]"`
  - `"fork"` in `BUILTIN_SLASH_NAMES` and `("fork", "Fork this session into a new session", Some("[--worktree | --no-worktree] [title]"))` in `BUILTIN_COMMANDS`
  - `pub async fn shell::initialize_empty_changes_ledger(parent_session_id: String, cwd: PathBuf, session_path: PathBuf) -> Result<(), String>`

- [ ] Implement `/fork` parser variant, `FORK_USAGE`, `BUILTIN_SLASH_NAMES`, `BUILTIN_COMMANDS`, and unit tests in `crates/shell/src/slash_commands.rs` and `crates/tandrio/src/input.rs`.
- [ ] Implement and export `initialize_empty_changes_ledger` with unit test in `crates/shell/src/session/changes.rs`, `crates/shell/src/session/mod.rs`, `crates/shell/src/lib.rs`.
- [ ] Wire `SlashCommand::Fork` in `crates/acp/src/commands.rs` and add test in `crates/acp/tests/commands.rs`.
- [ ] Verify with `cargo test -p shell slash_commands`, `cargo test -p shell changes`, and `cargo test -p acp --test commands`.

---

### Task 2: Git Worktree Creation & Rollback Module
**Files:**
- Create: `crates/tandrio/src/worktree.rs`
- Modify: `crates/tandrio/src/lib.rs`

**Interfaces:**
- Produces:
  - `pub(crate) struct CreatedWorktree { pub(crate) root: PathBuf, pub(crate) cwd: PathBuf, pub(crate) source_root: PathBuf, pub(crate) head_sha: String }`
  - `pub(crate) fn is_git_repo(cwd: &Path) -> bool`
  - `pub(crate) fn create_detached_worktree(worktree_base: &Path, source_cwd: &Path) -> Result<CreatedWorktree, String>`
  - `pub(crate) fn remove_worktree(source_root: &Path, worktree_root: &Path) -> Result<(), String>`

- [ ] Implement `crates/tandrio/src/worktree.rs` with `GIT_TERMINAL_PROMPT=0`, detached worktree creation, subdirectory offset preservation, safety check, and rollback.
- [ ] Add unit tests in `crates/tandrio/src/worktree.rs` and verify with `cargo test -p tandrio worktree::tests`.

---

### Task 3: TUI Slash Menu, `UiOperation::ForkingSession`, Fork Picker Overlay, and `@` Mention Cache Reset
**Files:**
- Modify: `crates/tandrio/src/tui/slash.rs`
- Modify: `crates/tandrio/src/ui/snapshots.rs`
- Modify: `crates/tandrio/src/tui/turn_status.rs`
- Modify: `crates/tandrio/src/ui/overlay.rs`
- Modify: `crates/tandrio/src/ui/input_event.rs`
- Create: `crates/tandrio/src/tui/overlays/fork.rs`
- Modify: `crates/tandrio/src/tui/overlays/mod.rs`
- Modify: `crates/tandrio/src/tui/app.rs`
- Modify: `crates/tandrio/src/tui/app/overlay_commands.rs`
- Modify: `crates/tandrio/src/tui/app/policy.rs`
- Modify: `crates/tandrio/src/tui/app/frame.rs`
- Modify: `crates/tandrio/src/tui/app/cards.rs`
- Modify: `crates/tandrio/src/tui/app/session_view.rs`

- [ ] Register `/fork` in `crates/tandrio/src/tui/slash.rs` and `UiOperation::ForkingSession` in `snapshots.rs` / `turn_status.rs`.
- [ ] Implement `ForkState`, `OverlayKind::Fork`, `OverlayOpen::Fork`, `InputEvent::ForkConfirm` / `ForkCancel`, and wire into `OverlayHost` & `TuiView`.
- [ ] Clear `@` mention cache in `TuiView::set_header`.
- [ ] Add TUI overlay & mention cache tests and verify with `cargo test -p tandrio tui::`.

---

### Task 4: Dynamic `cwd` & `writable_roots` Re-resolution in `SessionFactory`
**Files:**
- Modify: `crates/tandrio/src/config.rs`
- Modify: `crates/tandrio/src/lib.rs`
- Modify: `crates/tandrio/src/session_ui/mod.rs`
- Modify: `crates/tandrio/src/session_ui/session_ops.rs`
- Modify: `crates/tandrio/src/session_ui/commands.rs`
- Modify: `crates/tandrio/src/session_ui/input.rs`
- Modify: `crates/tandrio/src/session_ui_tests.rs`

- [ ] Expose `config::resolve_writable_roots` as `pub(crate)` and pass raw `writable_roots` through `SessionUiOptions`.
- [ ] Generalize `SessionFactory` to accept `SessionOpenTarget { cwd, resume_path }` and re-resolve `writable_roots` when `target_cwd != default_cwd`.
- [ ] Add unit test verifying `writable_roots` re-resolution and verify with `cargo test -p tandrio session_ui`.

---

### Task 5: End-to-End TUI `/fork` Flow, `ForkBarrier`, Rollback, Title & Confirmation
**Files:**
- Modify: `crates/tandrio/src/session_ui/session_ops.rs`
- Modify: `crates/tandrio/src/session_ui/commands.rs`
- Modify: `crates/tandrio/src/session_ui/input.rs`
- Modify: `crates/tandrio/src/session_ui/event_loop.rs`
- Test: `crates/tandrio/src/session_ui_tests.rs`

- [ ] Implement `has_active_or_pending_background_tasks`, `reject_fork_message`, `storage_layout_for_session_path`, and `start_fork_replace` in `session_ops.rs`.
- [ ] Wire `SlashCommand::Fork` in `commands.rs` and `InputEvent::ForkConfirm` / `ForkCancel` in `input.rs`.
- [ ] Acknowledge `SessionEvent::ForkBarrier` and handle `PostReplaceAction::Forked` in `event_loop.rs`.
- [ ] Add comprehensive integration tests in `session_ui_tests.rs` and verify with `cargo test -p tandrio session_ui_tests::fork`.

---

### Task 6: Final Workspace Verification
- [ ] Run `cargo test -p shell`, `cargo test -p acp --test commands`, `cargo test -p tandrio`, and `cargo check --workspace --all-targets`.
