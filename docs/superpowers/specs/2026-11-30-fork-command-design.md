# `/fork` Command & Git Worktree Fork Design

**Status**: Initial implementation landed on `main`; revised on 2026-12-12 to close audit gaps (root-only scope, busy/approval guards, dirty worktree warning, guarded worktree cleanup, `(fork)` title suffix, `parent_session_id` manifest tracking, managed worktree trust inheritance, `command_cwd` retargeting, ACP boundary, and acceptance criteria).

## 1. Intent & Why
Provide a `/fork` slash command in Tandrio that lets users branch the current conversation into a new, independent session — either in the current working directory or in a newly created isolated Git worktree — and immediately switch into the forked session to explore an alternative direction without preserving in-flight execution or mutating source history.

## 2. Goals, Non-goals, Anti-goals
- **Goals**
  - Shared syntax: `/fork [--worktree | --no-worktree] [title]`, where `[title]` is an optional manual session title (never sent as a prompt).
  - Root-only scope in TUI: `/fork` is excluded from the subagent slash whitelist (`is_subagent_allowed_command`), hidden in subagent `/` completion, and rejected if entered manually in a subagent view.
  - In TUI inside a Git repository when neither `--worktree` nor `--no-worktree` is passed: open a 2-choice overlay picker ("Use current directory" vs "Create new Git worktree"). Never auto-persist "Always/Never" preference into `config.toml`; `--worktree` / `--no-worktree` skip the picker explicitly.
  - Detect dirty Git status before opening the picker or executing `--worktree`, and warn explicitly in both the picker's worktree option and the post-fork confirmation notice that uncommitted changes remain in the source directory.
  - Outside a Git repository: skip the picker and fork in place (unless `--worktree` was explicitly passed, in which case reject with an error).
  - Reuse existing `SessionHandle::fork_history` + `chat::SessionTransactions` so full history, image attachments, rewind archive, stopped subagent tree, and usage metadata are atomically copied and ID-rewritten.
  - Initialize an empty `Ready` `ChangesLedger` (`.changes.json`) for the forked session so the TUI Changes panel remains active and tracks subsequent edits after the fork.
  - When forking into a Git worktree: create a clean detached HEAD worktree under `<storage_root>/.tandrio/worktrees/<short-id>/<repo-name>` preserving the relative subdirectory offset from repo root, fork the session into the new worktree's workspace, open the forked session in that new `cwd` (re-resolving raw `AppConfig.writable_roots`, `sampler.command_cwd`, and route `command_cwd` against `target_cwd`), and update TUI header/cwd/git branch/`@` mention cache.
  - Optional `[title]` sets a manual session title (`SessionMetaItem { title: Some(truncated), manual: true }`) on the forked session; omitted `[title]` inherits the source display title with a non-duplicating ` (fork)` suffix (preserving `manual` from source meta, capped at `SESSION_PREVIEW_TITLE_CHARS`), and persists `parent_session_id` in `.manifest.json` (keeping `child: false`).
  - Guarded worktree cleanup on session deletion: when deleting a session in TUI (`/delete` or `/resume` list deletion) whose `cwd` belongs to `<storage_root>/.tandrio/worktrees/<8-hex>/<repo>` with no remaining sibling sessions in that directory, remove clean worktrees whose `HEAD` is reachable from a branch/remote/tag, and retain dirty worktrees or unreferenced detached commits with an explicit warning and cleanup/rescue hint.
  - Show a clear post-fork confirmation referencing the original session ID, how to return, and — for worktree forks — the worktree path, manual `git worktree remove` command, and dirty status notice when applicable.
  - In ACP: `/fork` responds guiding the client to use the native `session/fork` RPC (consistent with `/steer`).
- **Non-goals**
  - No carrying over uncommitted/dirty working-tree files into the new worktree (clean HEAD checkout only).
  - No named branch creation for worktrees (detached HEAD only).
  - No persisted "Always/Never worktree" preference written automatically to `config.toml`.
  - No `/worktree` browser/cleanup slash command or interactive exit cleanup prompts.
  - No automatic prompt submission ("directive") via `/fork` arguments.
  - No turn-selection fork (like `/rewind` picker) and no CLI `--fork` startup flag.
  - No multi-pane/terminal-multiplexer spawning (`/fork pane|window`).
- **Anti-goals**
  - Never cancel active turns, mutate history, or delete the source session (`abandon_path` must always be `None`).
  - Never carry live session-scoped permission grants (`AllowSession`) across sessions into the fork.
  - Never implement a parallel simplified history-copy path in TUI that skips `SessionTransactions`.
  - Never deadlock the TUI event loop waiting on `SessionEvent::ForkBarrier`.
  - Never leave leaked/orphan git worktrees when `fork_history` fails before committing, and never silently delete dirty worktrees or unreferenced detached commits on session deletion.

## 3. Constraints & Semantics
- **Subagent view scope**:
  - `is_subagent_allowed_command` (`crates/shell/src/slash_commands.rs`) excludes `SlashCommand::Fork`.
  - In TUI subagent views, `/fork` is omitted from `/` slash completion (`slash_matches_for_scope`) and argument ghost hints (`slash_argument_ghost_for_scope`); submitting `/fork ...` manually rejects before command execution with `"Only available in root session"` and preserves the composer draft.
- **Busy guards, pending approvals & safe-point semantics**:
  - `/fork` only operates cleanly at turn boundaries (between turns), distinct from agent-internal mid-turn `fork_turns=all` child forks.
  - Both `/fork` command entry (`commands.rs`) and asynchronous `InputEvent::ForkConfirm` re-check (`input.rs`, guarding against state changes while the picker is open) must reject when any of the following hold:
    - A permission approval card is open or queued (`active_ask.is_some() || !queued_asks.is_empty()`), preventing forks over unclosed tool calls.
    - A session replace or delete is pending (`replace_phase.is_some() || delete_pending(...)`).
    - `/reload` is running (`reload_rx.is_some()`).
    - `session_busy(&self.queue, &self.compact_rx, &self.rewind_rx, &self.pending_model_switch)` is true.
    - Background tasks are running or have undelivered results (`!handle.running_tasks().is_empty()` or `handle.tasks()` running/`undelivered_count() > 0`).
    - The source session has no conversation turns (`session_is_empty(&self.handle)`).
  - `SessionHandle::fork_history` additionally checks `AgentTreeManager::freeze_for_fork` and `SessionActor::ForkBarrier` (rejecting if subagents, extensions, or resource reloads are active). Errors are surfaced cleanly without altering or terminating the source session.
- **Event loop & ForkBarrier**: `SessionHandle::fork_history` emits `SessionEvent::ForkBarrier { done }` and blocks up to 30s waiting for the event consumer to signal `done`. TUI runs the fork asynchronously inside `SessionReplacePhase` and acknowledges `SessionEvent::ForkBarrier` in `event_loop.rs`.
- **Source session & post-fork subagent tree state**:
  - Switching into the forked session via `install_prepared_session` shuts down the source session's in-process actors (`shutdown_subagents` + `retire`) and releases its writer lease so the source session can be opened again later via `/resume` without lock contention. Because `/fork` only starts when idle (no running turn, background tasks, or live subagents), retiring the in-process actor does not abort or drop any active work, and source transcript/files remain untouched.
  - Because `freeze_for_fork` rejects open/pending/running children, the forked subagent tree contains only stopped historical nodes (`Completed`, `Errored`, `Shutdown`, or `Interrupted`), remapped to fresh session/agent IDs owned by the forked session. Upon opening the fork, children are non-resident history snapshots: `list_agents` returns only live resident agents (`[]` initially), the right rail and `/subagents` display the historical snapshots, and no source-session completion notifications leak across.
- **Titles, manifest & `parent_session_id`**:
  - Explicit `[title]`: sanitized and truncated to `chat::SESSION_PREVIEW_TITLE_CHARS`, appended as `SessionMetaItem { title: Some(truncated), manual: true, creation_source: None }`.
  - Omitted `[title]`: derive the source display title from the forked history snapshot (latest non-creation-source-only `SessionMetaItem` non-empty title if present, else summarized first non-environment user turn or `"Untitled session"` for image-only first turn), inheriting `manual` from that source metadata (`false` if derived from user prompt). If non-empty and not already ending with `" (fork)"`, append `" (fork)"` while trimming the base so total length stays within `SESSION_PREVIEW_TITLE_CHARS` with the suffix intact, and push `SessionMetaItem`. Double-forking a session whose title already ends with `" (fork)"` does not stack `" (fork) (fork)"`.
  - Persist `parent_session_id: Option<String>` in `.manifest.json` (`set_manifest_parent_session_id`) immediately after installing the forked session, while keeping `child: false` so `/resume` lists the fork as a top-level session.
  - `/resume` remains scoped to sessions in the active workspace's `<dir_hash>` directory: in-place forks appear alongside the source session, whereas worktree forks reside under the worktree's `<dir_hash>`. The worktree confirmation toast explicitly tells users the source directory from which `/resume` returns to the original session.
- **Managed worktree trust, permissions & config boundaries**:
  - **Session permission isolation**: Every session opened by `host_session_factory` receives a fresh `permission.scoped_for_session()`, sharing live permission mode (`Default`/`AcceptEdits`/`Auto`/`Bypass`) while keeping one-session grants (`AllowSession`) isolated from the source session.
  - **WorkspaceTrust inheritance**: `UserWorkspaceTrustSource` resolves exact canonical matches against `[workspace].trusted_roots`. If a canonical root is not listed directly, and lies under the managed worktree root (`<tandrio_dir>/worktrees/<8-hex>/<repo>`) with a verified bidirectional linked-worktree registration (`.git` file <-> `<source>/.git/worktrees/<name>/gitdir` pointing back to `<worktree_root>`), it resolves trust using the corresponding canonical path in the source repository (preserving exact-match semantics for subdirectories and rejecting forged `.git` pointers).
  - **Dynamic retargeting vs static startup config**: When switching into `target_cwd`, `host_session_factory` re-resolves raw `AppConfig.writable_roots`, sets `sampler.command_cwd = Some(target_cwd.clone())` and updates per-session route `endpoint.command_cwd` (without mutating shared `RouteMemory.live`), and `SessionRuntimeAssembler` re-scans project skills and `AGENTS.md` for `target_cwd`. Startup `config.toml`, `mcp_servers`, and `role_catalog` snapshots remain unchanged until restart/reload.
- **Storage layout & worktree edge cases**:
  - Native sessions live at `<root>/.tandrio/sessions/<dir_hash>/<id>.jsonl` with `.manifest.json` backfilled on open (`backfill_manifest_on_open`). `storage_layout_for_session_path` derives `<root>` from `handle.session_path()` (`parent^4` after verifying `sessions` and `.tandrio`), using `<root>/.tandrio/worktrees` as the managed worktree root so tests using temp storage never pollute `$HOME`.
  - Empty/unborn Git repositories (`HEAD^{commit}` missing), non-UTF-8/invalid repo directory names (`.`, `..`, path separators), 8-hex bucket collisions (up to 32 `create_dir` retries), and missing/escaping relative subdirectories inside the detached checkout are detected and cleanly rolled back via `remove_worktree`. Submodules inside a repo behave according to standard `git worktree add --detach` semantics (not auto-initialized; running `/fork` inside a submodule uses that submodule's toplevel).
  - Guarded cleanup on session delete (`/delete` and `/resume` `DeleteListedSession`): runs only when `session_cwd` parses as `<root>/.tandrio/worktrees/<8-hex>/<repo>` with a verified linked registration and no other `.jsonl` session files (excluding `.rewind.jsonl`) remain in that workspace's session directory. Clean worktrees whose `HEAD` is contained in `refs/heads`, `refs/remotes`, or `refs/tags` are removed; dirty worktrees (`git status --porcelain --untracked-files=normal` non-empty), detached commits not contained in any ref, or unverifiable registrations are retained with an actionable warning.
- **ChangesLedger**: `SessionTransactions::fork_prefix_tree` does not create `.changes.json`; opening via `resume_path` would mark `ChangesLedger` permanently `unavailable`. Therefore TUI calls `initialize_empty_changes_ledger` after `fork_history` succeeds and before opening the forked session.
- **ACP local command invariant & `session/fork` boundary**: In ACP, local slash commands are persisted via `append_client_user` before `CommandExecutor::execute` runs and hold the foreground slot; therefore ACP `/fork` guides the client to call native `session/fork`. Standard ACP `v1::ForkSessionRequest` / `v2::ForkSessionRequest` only accept `session_id`, `cwd`, `additional_directories`, and `mcp_servers` (no `worktree` or `title` parameters); ACP `/fork` explicitly states that slash flags/titles are ignored and that worktrees/renaming must be handled via client-side checkout + `cwd` and subsequent `/rename`.

## 4. Approaches Considered
- **Selected**: Reuse `SessionHandle::fork_history` + `SessionTransactions` + `SessionReplacePhase`; Codex-style clean detached HEAD worktree creation + 2-choice TUI picker with dirty warning + `--worktree`/`--no-worktree` flags + guarded cleanup on delete + managed worktree trust inheritance + non-duplicating ` (fork)` auto-title + `parent_session_id` manifest metadata; ACP guides to `session/fork`.
- **Rejected**:
  - Dirty working-tree CoW copy (Grok-build `xai-fast-worktree` style): much higher complexity and edge cases (untracked/ignored/binary/deletions/rollback) for v1.
  - Treating `[title]` as an automatic first prompt ("directive"): surprises users accustomed to `/rename` naming semantics and risks unintended model turns.
  - Auto-persisting picker choice into `config.toml`: risks unexpected user-config rewrites; explicit flags handle non-interactive shortcuts cleanly.
  - Unconditional `rm -rf` worktree deletion on session delete: risks silently destroying uncommitted edits or detached commits.
  - ACP `/fork` executing in-band fork: would pollute forked history with the `/fork` `UserItem` or require invasive changes to `chat` history-matching invariants.

## 5. Detailed Design
- **Shared parser (`crates/shell/src/slash_commands.rs`)**: `SlashCommand::Fork { worktree: Option<bool>, title: Option<String> }`, `FORK_USAGE = "/fork [--worktree | --no-worktree] [title]"`, `"fork"` in `BUILTIN_SLASH_NAMES` and `BUILTIN_COMMANDS` (`"Fork this session with an optional title"`), omitted from `is_subagent_allowed_command`.
- **Manifest parent link (`crates/chat/src/catalog.rs`, `crates/chat/src/lib.rs`)**: optional `parent_session_id` on `SessionManifestFile` + `set_manifest_parent_session_id` / `read_manifest_parent_session_id`.
- **Changes helper (`crates/shell/src/session/changes.rs`)**: `initialize_empty_changes_ledger(parent_session_id, cwd, session_path)` initializes an empty `Ready` `.changes.json`.
- **Git worktree (`crates/tandrio/src/worktree.rs`)**: `is_git_repo`, `is_git_dirty`, `create_detached_worktree`, `remove_worktree`, `resolve_managed_worktree_origin`, `cleanup_managed_worktree_for_deleted_session`, `format_managed_worktree_cleanup_warning`, `shell_quote_path`.
- **Workspace trust (`crates/tandrio/src/config/workspace_trust.rs`)**: `UserWorkspaceTrustSource` resolves verified managed linked worktrees back to source repo canonical path via `resolve_managed_worktree_origin`.
- **TUI overlay & status**: `/fork` in `slash.rs`, `UiOperation::Forking`, `OverlayKind::Fork` / `OverlayOpen::Fork { title, dirty }` / `InputEvent::ForkConfirm` / `InputEvent::ForkCancel`, `overlays/fork.rs` (with dirty warning copy), and clearing `@` mention cache in `TuiView::set_header`.
- **Dynamic `cwd` & fork lifecycle (`crates/tandrio/src/session_ui/`)**: `SessionOpenTarget { cwd, resume_path }`, `PostReplaceAction::Forked { source_id, source_cwd, title, into_worktree, source_dirty }`, `SessionReplaceRequest` with `abandon_path: None`, `retarget_wiring_policy` + `sampler.command_cwd`/route `command_cwd` update in `host_session_factory`, `derive_auto_fork_title`, `SessionEvent::ForkBarrier` ack in `event_loop.rs`, post-install `parent_session_id` + title write + confirmation message, and guarded worktree cleanup in `/delete` & `DeleteListedSession`.
- **ACP (`crates/acp/src/commands.rs`)**: `SlashCommand::Fork { .. }` -> `"use session/fork to fork this session (slash flags and title are ignored; create any worktree on the client, pass its cwd, and use /rename afterwards)"`.

## 6. Acceptance Criteria
1. **Subagent restriction**: In subagent view, `/` completion hides `/fork`, and manually submitting `/fork` rejects with `"Only available in root session"` while preserving input draft.
2. **Busy & approval guards**: `/fork` and `InputEvent::ForkConfirm` reject when a permission prompt (`active_ask`/`queued_asks`), turn/queue, `/compact`, `/rewind`, `/reload`, model switch, replace/delete, active background task, or active subagent is pending, leaving source state and transcript untouched.
3. **Dirty worktree warning**: Inside a dirty Git repo, `/fork` picker highlights that uncommitted changes stay in the current directory, and `/fork --worktree` post-fork notice also warns about uncommitted changes remaining in the source directory.
4. **Worktree checkout, trust & command cwd**: `/fork --worktree` creates a clean detached HEAD checkout preserving subdir offset, initializes a `Ready` `.changes.json`, inherits `WorkspaceTrust::Trusted` when the source repo is trusted (without trusting subdirs or forged `.git` pointers), sets `sampler.command_cwd` and route `command_cwd` to the worktree `cwd`, isolates temporary `AllowSession` grants, and includes source ID, return instruction, worktree path, and `git worktree remove` command in the confirmation.
5. **Title & manifest**: Explicit `[title]` sets `manual: true` title; omitted `[title]` appends non-duplicating ` (fork)` within `SESSION_PREVIEW_TITLE_CHARS`; `.manifest.json` records `parent_session_id` with `child: false`.
6. **Guarded delete cleanup**: Deleting the last session of a managed worktree automatically removes clean, branch/ref-contained worktrees; dirty worktrees and unreferenced detached commits are preserved with an actionable warning naming the path and `git worktree remove` (and branch hint for detached commits).
7. **ACP boundary**: `/fork` in ACP responds starting with `"use session/fork to fork this session"` and documents that slash flags/title are ignored.
