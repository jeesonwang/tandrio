# `/fork` Command & Git Worktree Fork Design

## 1. Intent & Why
Provide a `/fork` slash command in Tandrio that lets users branch the current conversation into a new, independent session — either in the current working directory or in a newly created isolated Git worktree — and immediately switch into the forked session to explore an alternative direction without affecting the original session.

## 2. Goals, Non-goals, Anti-goals
- **Goals**
  - Shared syntax: `/fork [--worktree | --no-worktree] [title]`.
  - In TUI inside a Git repository when neither `--worktree` nor `--no-worktree` is passed: open a 2-choice overlay picker ("Use current directory" vs "Create new Git worktree").
  - Outside a Git repository: skip the picker and fork in place (unless `--worktree` was explicitly passed, in which case reject with an error).
  - Reuse existing `SessionHandle::fork_history` + `chat::SessionTransactions` so full history, image attachments, rewind archive, subagent tree, and usage metadata are atomically copied and ID-rewritten.
  - Initialize an empty `Ready` `ChangesLedger` (`.changes.json`) for the forked session so the TUI Changes panel remains active and tracks subsequent edits after the fork.
  - When forking into a Git worktree: create a clean detached HEAD worktree under `<storage_root>/.tandrio/worktrees/<short-id>/<repo-name>` preserving the relative subdirectory offset from repo root, fork the session into the new worktree's workspace, open the forked session in that new `cwd` (re-resolving raw `AppConfig.writable_roots` against `target_cwd`), and update TUI header/cwd/git branch/`@` mention cache.
  - Optional `[title]` sets a manual session title (`SessionMetaItem { title: Some(truncated), manual: true }`) on the forked session; omitted title preserves inherited title/history.
  - Show a clear post-fork confirmation referencing the original session ID (and worktree path when forked to a worktree) so the user knows how to return.
  - In ACP: `/fork` responds guiding the client to use the native `session/fork` RPC (consistent with `/steer`).
- **Non-goals**
  - No carrying over uncommitted/dirty working-tree files into the new worktree (clean HEAD checkout only).
  - No named branch creation for worktrees (detached HEAD only).
  - No persisted "Always/Never worktree" preference in `config.toml`.
  - No worktree browser/cleanup command (`/worktree` or exit cleanup prompts).
  - No turn-selection fork (like `/rewind` picker) and no CLI `--fork` startup flag.
  - No multi-pane/terminal-multiplexer spawning (`/fork pane|window`).
- **Anti-goals**
  - Never cancel, mutate, or delete the source session (`abandon_path` must always be `None`).
  - Never implement a parallel simplified history-copy path in TUI that skips `SessionTransactions`.
  - Never deadlock the TUI event loop waiting on `SessionEvent::ForkBarrier`.
  - Never leave leaked/orphan git worktrees when `fork_history` fails before committing.

## 3. Constraints
- **Event loop & ForkBarrier**: `SessionHandle::fork_history` emits `SessionEvent::ForkBarrier { done }` and blocks up to 30s waiting for the event consumer to signal `done`. TUI must run the fork asynchronously inside `SessionReplacePhase` and acknowledge `SessionEvent::ForkBarrier` in `event_loop.rs`.
- **Storage layout**: Native sessions live at `<root>/.tandrio/sessions/<dir_hash>/<id>.jsonl` with `.manifest.json` backfilled on open (`backfill_manifest_on_open`). Derive `SessionStorageLayout { root }` from `handle.session_path()` (`parent^4` after verifying `sessions` and `.tandrio`), and use `<root>/.tandrio/worktrees` as the managed worktree root so tests using temp storage never pollute `$HOME`.
- **Busy, background task & empty guards**: Reject `/fork` when `session_busy(&self.queue, &self.compact_rx, &self.rewind_rx)` is true, when background tasks are running or have undelivered results (`!handle.running_tasks().is_empty()` or `handle.tasks()` running/undelivered), when a replace/delete is pending, or when `session_is_empty(&self.handle)` is true. Do not cancel running turns or kill active background tasks.
- **Subagents / live actor busy**: `SessionHandle::fork_history` already checks `AgentTreeManager::freeze_for_fork` and `SessionActor::ForkBarrier` (rejecting if subagents/extensions/skills reload are busy). Surface those errors cleanly and keep the source session active.
- **ACP local command invariant**: In ACP, local slash commands are persisted via `append_client_user` before `CommandExecutor::execute` runs and hold the foreground slot; therefore ACP `/fork` guides the client to call native `session/fork`.
- **ChangesLedger & writable_roots**:
  1. `SessionTransactions::fork_prefix_tree` does not create `.changes.json`; opening via `resume_path` would mark `ChangesLedger` permanently `unavailable`. Therefore TUI initializes an empty `Ready` `.changes.json` after `fork_history` succeeds and before opening the forked session.
  2. Startup `session_wiring_from_app_config` pre-resolves `cfg.writable_roots` against startup `cwd`. Therefore `host_session_factory` retains raw `writable_roots` and re-resolves them against `target_cwd` when switching into a worktree.

## 4. Approaches Considered
- **Selected**: Reuse `SessionHandle::fork_history` + `SessionTransactions` + `SessionReplacePhase`; Codex-style clean detached HEAD worktree creation + 2-choice TUI picker + Grok-build `--worktree`/`--no-worktree` flags + oh-my-pi-style source-session return hint; ACP guides to `session/fork`.
- **Rejected**:
  - Dirty working-tree CoW copy (Grok-build `xai-fast-worktree` style): much higher complexity and edge cases (untracked/ignored/binary/deletions/rollback) for v1.
  - ACP `/fork` executing in-band fork: would pollute forked history with the `/fork` `UserItem` or require invasive changes to `chat` history-matching invariants.

## 5. Detailed Design
- **Shared parser (`crates/shell/src/slash_commands.rs`)**: `SlashCommand::Fork { worktree: Option<bool>, title: Option<String> }`, `FORK_USAGE = "/fork [--worktree | --no-worktree] [title]"`, `"fork"` in `BUILTIN_SLASH_NAMES` and `BUILTIN_COMMANDS`.
- **Changes helper (`crates/shell/src/session/changes.rs`)**: `initialize_empty_changes_ledger(parent_session_id, cwd, session_path)` initializes an empty `Ready` `.changes.json`.
- **Git worktree (`crates/tandrio/src/worktree.rs`)**: `is_git_repo`, `create_detached_worktree`, `remove_worktree` using `git -C ... worktree add --detach` under `<root>/.tandrio/worktrees/<8-hex>/<repo>`, preserving subdirectory offset and rolling back on failure.
- **TUI overlay & status**: `/fork` in `slash.rs`, `UiOperation::ForkingSession` (`"Forking session…"`), `OverlayKind::Fork` / `OverlayOpen::Fork` / `InputEvent::ForkConfirm` / `InputEvent::ForkCancel`, `overlays/fork.rs`, and clearing `@` mention cache in `TuiView::set_header`.
- **Dynamic `cwd` & fork lifecycle (`crates/tandrio/src/session_ui/`)**: `SessionOpenTarget { cwd, resume_path }`, `PostReplaceAction::Forked`, `SessionReplaceRequest` with `abandon_path: None`, `SessionEvent::ForkBarrier` ack in `event_loop.rs`, post-install `SessionMetaItem` title write and confirmation message.
- **ACP (`crates/acp/src/commands.rs`)**: `SlashCommand::Fork { .. }` -> `"use session/fork to fork this session"`.
