# Read-Before-Edit & Staleness Guard Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Require a current session read before editing an existing file, require full coverage before overwriting it, and reject failures before the permission prompt whenever policy permits verification. Recheck at execution across native disk, ACP editor buffers, and remote workspaces.

**Architecture:** Keep a session-scoped `FileReadState` with normalized content digests and line coverage. Use `FileBackend` for current snapshots and conditional writes, `FileOpLock` for in-process ordering, and observed tool results to reconstruct the evidence retained by compaction, rewind, resume, and child forks.

**Tech Stack:** Rust workspace, `sha2`, `tokio`, `tokio-util`, `async-trait`, and `serde_json`.

**Spec:** [Read-Before-Edit design](../specs/2026-11-28-read-before-edit-design.md)

**Baseline `main` commit:** `f0aa0c3a1579a818fe7bfef3f8e9a0a6957a9886`

The design's metadata fast path, path-only compaction rules, and post-dispatch restoration order are superseded by the contracts below. On this baseline, `edit_file` accepts `file_path`. The `path` fallback in lock-key extraction does not extend tool parsing or policy access declarations.

## Global Constraints

- Evaluate effective policy and write boundaries before reading content or looking up an edit baseline. An edit denied by policy returns `InvocationOutcome::Denied`. `accept_edits`, remembered approval, and bypass mode leave read-before-edit in force.
- Preserve the explicit `Read: Deny` and permitted `Edit` behavior of `write_file`. Skip the read and the create-versus-update probe, preserve `prior_existence_unknown: true`, and keep the existing blind-write path. `Read: Deny` on `edit_file` still denies the edit.
- `Read: Ask` is approval-scoped. `edit_file` may defer content verification until execution only when its own approved access set grants the read. `write_file` remains an edit-only permission request. A blocked read cannot authorize an overwrite, even with an earlier full-file read.
- A digest describes the bytes read or written by one operation. Normalize a leading UTF-8 BOM and CRLF before hashing. Use the backend revision from the exact execution snapshot when committing an update. Path-level `mtime + len` is not proof of byte equality and is omitted from this implementation.
- Conditional creation must fail without writing if the target has appeared, including when the target is a symlink. Existing-file updates retain `WritePrecondition::CheckRevision` and its documented best-effort guarantee on native, ACP v1, and MCP backends. The in-process lock does not provide atomic compare-and-swap against external writers.
- A remote workspace or non-local file source uses logical paths for read-state keys. Use lexical policy, grant, and lock paths for operations against a remote workspace or non-local authority. An ACP split session may intentionally edit native disk through its native backend, using native guards and locking for that edit. The editor read must be compared with the disk snapshot before the edit.
- Store at most 4096 baselines, with LRU eviction. Store digests and line intervals in the state. Keep `JSONL_SCHEMA_VERSION` and the existing result envelope. Use a bounded optional metadata field on the existing tool-result display object for replay evidence. Keep file bodies, editor revision tokens, and attachment bodies out of this metadata.
- `ToolContext::new` defaults to disabled tracking for isolated callers. All live builtin file-tool entry points use the guarded context.

## Review Findings and Regression Coverage

| Finding | Contract | Regression |
| --- | --- | --- |
| 1. Version and commit can diverge | Verify the exact execution snapshot, and publish a new file only if the destination is absent. | `read_before_edit_rejects_same_size_rewrite_even_when_mtime_matches`, `read_before_edit_commits_only_the_verified_revision`, `conditional_create_preserves_concurrently_created_file` (Tasks 1–2) |
| 2. `Skip` can authorize unchecked writes | An error is terminal, and only explicit `Read: Deny` with permitted `Edit` keeps the confidential blind-write contract. | `read_before_edit_snapshot_error_never_retries_into_write`, `read_ask_write_requires_current_read_proof`, `read_before_edit_read_denied_preserves_prior_existence_unknown` (Tasks 1–2) |
| 3. Partial coverage can cross versions | Reset or safely retain ranges at a proven edit transition. Compact only with evidence for the active version or its proven edit chain. | `read_before_edit_deleted_covered_lines_do_not_cover_shifted_lines`, `compact_ignores_full_write_and_ranges_from_old_versions` (Tasks 2 and 4) |
| 4. Cold restore can overwrite current reads | Initialize before attachments and the first streamed or persisted batch. | `cold_resume_first_batch_keeps_early_read`, `cold_resume_first_turn_keeps_file_mention`, `cancelled_read_history_restore_is_retryable` (Task 4) |
| 5. Fork can inherit unseen attachment content | Derive child state from evidence visible in the child's copied history. An attachment present only in the parent's model request grants no child coverage. | `fork_all_excludes_request_only_file_mentions`, `fork_all_excludes_uncommitted_reads_and_edits` (Task 4) |
| 6. Remote paths can reach host filesystem probes | Use one key mode across standalone and edit sources, keep remote policy and path checks lexical, and select an attachment source before attempting I/O. | `logical_keys_ignore_host_symlink_layout`, `remote_file_operations_do_not_use_host_paths`, `client_editor_authority_ignores_host_symlinks` (Tasks 1, 3 and 5) |
| 7. Cold replay can mistake a page for the whole file or attach the wrong result | Verify the reported total line count, and use existing batch and result bindings for v4 history. | `resume_does_not_promote_default_page_after_truncate`, `replay_uses_observed_batch_binding_for_reused_call_id` (Task 4) |
| 8. Batch preflight can disagree with the lock and argument schema | Use the same component-aware overlap as `FileOpLock` and keep `file_path` as the accepted `edit_file` field. | `edit_wait_uses_lock_path_overlap`, `same_batch_edit_waits_for_conflicts_and_respects_cancel`, `replay_ignores_edit_file_path_alias` (Tasks 3–4) |

## File Structure

| Files | Responsibility |
| --- | --- |
| `crates/tools/Cargo.toml`, `crates/tools/src/{file_read_state,bridge,tool,rules,lib}.rs` | Define state, versioned read and edit evidence, guard outcomes, and context wiring. |
| `crates/tools/src/{anchored,file_op_lock,preview}.rs`, `crates/tools/src/backends/{fs,native_fs}.rs` | Add conditional native creation, share path-overlap semantics, and reuse verified preview snapshots. `LocalToolFiles` lives in `tool.rs`. |
| `crates/acp/src/client_fs.rs`, `crates/mcp/src/workspace_backend.rs` | Honor conditional-write capabilities without silently using unconditional ACP or MCP writes. |
| `crates/tools/src/implementations/{read_file,edit_file,write_file}.rs`, `crates/tools/tests/edit_tools.rs`, `crates/agent/src/prompt.rs` | Produce tool evidence, enforce execution checks, and align prompts. Update `ToolContext` literals throughout the tools crate. |
| `crates/shell/src/session/{tool_calls,mentions,turn,steer}.rs` | Resolve policy before preflight, fence conflicting calls, persist observed evidence, and manage request-scoped attachment evidence. |
| `crates/shell/src/host.rs`, `crates/shell/src/session/{file_read_history,compact,rewind_cmd,commands,actor,mod}.rs`, `crates/shell/src/subagents/{factory,manager}.rs` | Reconstruct retained evidence and initialize root and child session state. |
| `crates/chat/src/{actor,handle,lib}.rs` | Carry existing history bindings at lifecycle boundaries if the caller currently receives only items. |
| `crates/shell/tests/{read_before_edit,turn_loop,multiagent_acceptance}.rs`, `crates/acp/tests/{permission,subagents,client_fs,remote_error_privacy_evidence}.rs`, `crates/mcp/tests/write_admission.rs` | Verify the live workflows and update affected fixtures. |

---

### Task 1: Versioned Read State and Validation

**Files**

- Create `crates/tools/src/file_read_state.rs`.
- Modify `crates/tools/Cargo.toml` and `crates/tools/src/{bridge,lib,rules,tool}.rs`. Update `ToolContext` struct literals and constructors that need defaults for the new fields.

**Interfaces**

- `FileReadKey` identifies a workspace and a normalized path. `FileReadPathMode::{Native, Logical}` is chosen once from the workspace and both the standalone and edit backends. `track_key(cwd: &Path, workspace: Option<&WorkspaceIdentity>, mode: FileReadPathMode, path: &Path) -> FileReadKey` accepts an already resolved path or joins a relative path against `cwd`. `Native` canonicalizes the nearest existing parent and preserves the raw leaf. `Logical` uses `logical_workspace_path` without a host lookup.
- `FileReadEntry` stores `digest: [u8; 32]`, `total_lines: usize`, merged 1-based inclusive `covered_lines`, `full_read`, and an LRU stamp. `FileReadState` applies and looks up entries and can snapshot or replace the map. The state exposes `apply(&self, evidence: &FileReadEvidence)` for both live and replay paths.
- `FileReadEvidence` has `Read { key, digest, total_lines, covered_range, truncated_for_context }`, `Write { key, digest, total_lines }`, and `Replace { key, before_digest, after_digest, total_lines, retain_partial_ranges }` variants. All are bounded and contain no text. A read with a new digest resets coverage. A real empty text file counts as fully read. A context-truncated read still establishes a digest for targeted edits and contributes no coverage.
- `validate_edit_precondition(ctx: &ToolContext, path: &Path, op: EditOpKind) -> Result<EditPrecondition, EditGuardError>` returns one of `Untracked`, `ConfidentialWrite`, `DeferredReadApproval`, `Missing`, or `Verified { text: String, revision: TextRevision }`. Only `Verified` carries existing file bytes and the revision to use. `EditGuardError` distinguishes unread, stale, incomplete coverage, blocked read, and the existing backend error.
- `ToolBridge::file_reads(&self) -> &FileReadState` exposes committed session state. `ToolContext` carries the selected path mode and optional read state. `ReadPathGuard::is_read_denied(&self, path: &Path) -> bool` distinguishes an effective hard denial from an unapproved ask.

- [ ] **Step 1.1: Add failing state and guard tests**

  - `read_state_merges_ranges_only_for_matching_digest` covers adjacent ranges, changed-content reset, empty file, truncated read, eviction at 4096 entries, and `edit_file` preserving a previous full read only on a matching predecessor digest.
  - `read_state_normalizes_bom_and_crlf` checks BOM/CRLF equality, standalone CR preservation, and changed-content inequality.
  - `logical_keys_ignore_host_symlink_layout` uses a host directory symlink and a non-local workspace/authority. Two distinct logical paths stay distinct even when they would resolve to the same host inode. Native parent aliases converge and a native leaf symlink remains a distinct key.
  - `read_ask_write_requires_current_read_proof` uses a fake backend with read and write counters. An unread target and a previously fully read target under blocked `Read: Ask` both reject overwrite with zero content reads or writes. A prior partial read cannot unlock a full overwrite. `edit_file` with a baseline returns `DeferredReadApproval` during preview only; execution without approval fails closed.
  - `edit_guard_returns_snapshot_error_without_retry` injects one backend error followed by a valid snapshot. The checked call returns the first error, makes exactly one read, and exposes no verified snapshot.

- [ ] **Step 1.2: Run the new state and guard tests**

  Run `cargo test -p tools file_read_state`. Confirm failures isolate the missing state and guard behavior.

- [ ] **Step 1.3: Implement state and guard wiring**

  - Compute the SHA-256 digest from the actual bytes of a backend snapshot. Do not collect file metadata after reading or use a cached revision token to stand in for a digest. Compare current text with the baseline even if file size and mtime are unchanged. Return that same text and revision to the caller.
  - In the explicit `Read: Deny` branch for `write_file`, return `ConfidentialWrite` before any baseline lookup or existence check. Return the existing permission denial for `edit_file`. For unapproved `Read: Ask`, report unread or partial when identifiable from state, defer a read only for a `edit_file` preview with an eligible read approval, and otherwise fail closed. Task 2 adds the native existence-only exception for conditional creation.
  - With ordinary read access, distinguish `TextSnapshot::Missing` from a backend error. A missing `edit_file` still reports the existing not-found failure. Snapshot errors propagate to the tool, including cancellation and sanitized backend errors. They never authorize a retry outside the guard.
  - Apply replace evidence only on the expected predecessor digest. If its evidence cannot continue the recorded chain, keep the new digest available for targeted edits with empty coverage. An unchanged digest keeps current coverage. A real version transition preserves full coverage only when inherited from the matching full predecessor. Task 2 supplies the proof for partial range retention.
  - Set `file_reads: None` on isolated context construction, and compile all callers after adding fields.

- [ ] **Step 1.4: Verify and commit**

  Run `cargo test -p tools`. Commit the state and guard changes after all tests pass.

### Task 2: Bind Builtin Edits to Verified Snapshots and Conditional Writes

**Files**

- Modify `crates/tools/src/implementations/{read_file,edit_file,write_file}.rs`, `crates/tools/src/{anchored,preview,tool}.rs`, `crates/tools/src/backends/{fs,native_fs}.rs`, and `crates/tools/tests/edit_tools.rs`.
- Modify `crates/acp/src/client_fs.rs`, `crates/mcp/src/workspace_backend.rs`, and `crates/agent/src/prompt.rs`.

**Interfaces**

- Add `WritePrecondition::CreateIfAbsent`. Expose a backend capability check for conditional creation, defaulting to unsupported. Under `Read: Ask` a native backend may use a guarded, write-authorized, no-follow absence check that reads no bytes. Unknown or present results cannot proceed. Do not make this probe under `Read: Deny`.
- Add `ToolRunResult.file_read_evidence: Option<FileReadEvidence>`, defaulting to `None`. Builtins emit evidence; Task 3 applies it to live state at the accepted-result boundary. Direct tool tests emulate that boundary by applying only evidence from successful results.
- Add a path for `permission_preview_for` to reuse the verified `edit_file` snapshot in Task 3. Preserve existing diff generation and output format.

- [ ] **Step 2.1: Add failing tool, backend, and prompt regressions**

  - `read_before_edit_rejects_same_size_rewrite_even_when_mtime_matches` changes `old` to `new`, restores the exact prior mtime, and checks that both edit tools fail stale and preserve `new`. A touch-only case must pass.
  - `read_before_edit_commits_only_the_verified_revision` uses a mock backend with a deterministic pause after execution validation. Change the file before commit, verify the passed revision belongs to the checked bytes, and assert a conflict without overwriting the new contents. Exercise both edit tools.
  - `conditional_create_preserves_concurrently_created_file` places a different file between the absent observation and native publication. Assert a conflict, unchanged destination bytes, and cleaned staging files. Repeat with an existing leaf symlink and verify that both link and target are untouched. The normal branch still creates nested paths.
  - `read_before_edit_snapshot_error_never_retries_into_write` returns a transient read error followed by a valid snapshot. Each edit fails from the first error, with no second read or commit for that invocation. A new invocation runs the complete guard again.
  - `read_before_edit_read_denied_preserves_prior_existence_unknown` runs with tracking enabled. Existing and missing targets produce identical protected-write display, with zero reads or existence probes in the guard. The permitted native `Read: Ask` creation path requires proved absence and conditional commit; an existing target rejects overwrite.
  - `read_before_edit_deleted_covered_lines_do_not_cover_shifted_lines` reads lines 1–2 of five, deletes those two lines, then reads only line 3 of the resulting file. `write_file` must still reject. A single-line replacement wholly within covered lines retains those ranges, so reading the previously unread remainder can complete coverage.
  - Keep regressions for unread edits, chained writes, 16 KiB truncation, the empty text case, image reads, past-EOF slices, and client buffer divergence. Verify that the edit prompt text is added only when `read_file` and an edit tool are registered.

- [ ] **Step 2.2: Run the new tests**

  Run `cargo test -p tools --test edit_tools read_before_edit`, `cargo test -p tools conditional_create`, and `cargo test -p agent prompt` separately so one expected failure does not suppress the others.

- [ ] **Step 2.3: Integrate tool evidence and conditional writes**

  1. `read_file` retains the existing binary/image handling and text fallback. Hash the complete UTF-8 bytes used to produce the numbered result. Only successful text slices or a real empty file emit evidence. Compute truncation from the same `MAX_DISPLAY_BYTES` rule as the persisted model output. A zero-length slice of a nonempty file grants no read.
  2. `edit_file` checks policy and nonempty `old_string`, then validates while holding the existing execution lock. Use the verified text for matching, diff, and `CheckRevision`. Never recapture a newer revision for the same update. Emit `Replace` only after a confirmed successful write. For partial coverage, set `retain_partial_ranges = true` only if all affected matches are inside already-covered lines, neither side contains a newline, and line count remains unchanged. Otherwise clear partial ranges. A known full predecessor stays full.
  3. `write_file` uses `Verified` for `CheckRevision`, `Missing` for `CreateIfAbsent`, and `ConfidentialWrite` for the existing blind-write path. `Untracked` preserves the isolated-call behavior. `DeferredReadApproval` must never reach a commit branch. For native `Read: Ask` creation, check absence through the write-authorized backend path and still use `CreateIfAbsent`. Protected writes do not probe or re-read to seed state.
  4. Extend the native anchored writer and `LocalToolFiles` to stage inside the target directory and use a no-replace publication primitive, such as anchored same-directory `linkat` followed by temporary-name cleanup. Map an occupied leaf to `BackendErrorKind::Conflict`, preserve no-follow and durability semantics, and keep the confirmed outcome if only post-publication cleanup fails. A platform without this primitive returns `Unsupported` before mutation. Existing update paths keep their current guarantee.
  5. ACP v1 `fs/write_text_file` and the current MCP binding do not expose atomic create-if-absent. Return `Unsupported` before dispatching a write, and have the live preflight surface this for missing-file writes before prompting. Do not define a new ACP or MCP wire method in this plan. Native disk fallback in a split ACP session uses the native capability.
  6. On confirmed writes, associate evidence with the submitted text. If a supplied post-write snapshot reports a different digest, emit no write evidence. Failed or unconfirmed commits cannot advance the baseline. Retain existing operation receipts, quarantine, change observer, and fault-injection behavior.
  7. Update tool descriptions and `render_tools_section`. Only roles with `read_file` and an edit tool receive the prompt addition; read-only role output remains byte-for-byte stable.

- [ ] **Step 2.4: Verify and commit**

  Run `cargo test -p tools -p agent -p mcp -p acp --lib` and `cargo test -p tools --test edit_tools`. Commit Task 2 after the existing and new tests pass.

### Task 3: Pre-Permission Gate, Batch Ordering, and Request Attachments

**Files**

- Modify `crates/shell/src/session/{tool_calls,mentions,turn,steer}.rs`, `crates/tools/src/{file_op_lock,lib,preview}.rs`, and request attachment plumbing in `crates/protocol/src/request_payload.rs` only as needed to report whether the target row was present.
- Create `crates/shell/tests/read_before_edit.rs` and add the Task 3 scenarios here.

**Interfaces**

- Extract `file_paths_overlap(a: &Path, b: &Path) -> bool` from the existing lock logic for reuse in the conflict wait.
- Pass the effective `FileReadPathMode` and a batch-local `FileReadState` into `guarded_context`. Keep the immutable path mode consistent for both the edit and standalone contexts.
- Return request attachment evidence as `AttachedFileRead` carrying the same `FileReadEvidence::Read` data. Keep that evidence request-scoped, separate from committed tool evidence.
- Preserve the normal presentation shape of `ToolResultItem.display`. When an observed builtin result carries file-read evidence, write it to an optional `file_read_evidence` member of the serialized display object, with its own `version: 1`. Existing `type` and `data` remain readable by current presentation consumers. Task 4 decodes this metadata independently of display rendering.

- [ ] **Step 3.1: Add failing shell and attachment tests**

  - `edit_wait_uses_lock_path_overlap` covers same-file paths, `list_dir("src")` and `grep(path="src")` versus an edit under `src`, `src` versus `src2`, unrelated siblings, and `Exclusive`. Use parsed builtin arguments and the real lock key.
  - `same_batch_edit_waits_for_conflicts_and_respects_cancel` uses deterministic barriers in both the streamed and persisted paths. Assert read-then-edit and overlapping directory-slot ordering before preflight, unrelated paths progress, and parent or batch cancellation prevents a permission request for the pending edit.
  - `remote_file_operations_do_not_use_host_paths` uses a remote logical path that also exists on the host. Both regular and steer mentions omit the host bytes. Preflight uses the remote policy and backend result even when the host symlink would produce a different boundary verdict.
  - `file_mentions_only_authorize_requests_that_include_the_attachment` covers full, ranged, empty, out-of-range, too-large, binary, denied, and missing prompt-row cases. Include automatic compaction, an omitted steer interjection, and `@file` followed by a confirmed `edit_file` and a later model request that still carries that attachment and edit result. Evidence follows the actual request and preserves the new digest through the visible edit chain.
  - `discarded_early_read_does_not_authorize_later_edits` discards a streamed call absent from the final sample and confirms the next batch lacks that baseline. Add a persistence-failure case and verify that uncommitted evidence is not published.

- [ ] **Step 3.2: Run the targeted tests**

  Run `cargo test -p shell --lib mentions::tests`, `cargo test -p shell --lib tool_calls::tests`, and the named Task 3 cases in `cargo test -p shell --test read_before_edit`.

- [ ] **Step 3.3: Wire policy, scheduling, persistence, and attachments**

  1. After prepared access evaluation and effective denial checks, preflight only registered builtin file edits. Use `PermissionPolicy::contains_write_path` or the same `WritePathGuard` check with the effective path mode, so preflight and execution agree on the authorized roots. Run the edit guard before `permission_preview_for` and `request_preview`. A guard failure returns a terminal result and no permission request. Reuse the verified snapshot for a search-replace diff. A deferred `Read: Ask` preview cannot inspect protected text; execution validates again with that call's exact approval.
  2. Select the active authority before path policy evaluation, grant lookup, lock-key construction, or attachment resolution. Apply `PermissionPolicy::with_workspace_path_mode` to the operation's effective policy so both remote namespaces and non-local editor authorities use lexical policy and guard checks, even for an editor with a native workspace namespace. An explicit local disk fallback keeps native write authorization and native locking, while the two contexts use the same logical read-state key. Backend-proved identity and existing policy rules remain authoritative.
  3. Wait for conflicting unfinished prior slots in both `finish_batch` and the persisted-batch loop, before edit preflight. Share `FileOpLock` path overlap logic and keep `Exclusive` conflicts. Obtain arguments via the existing repair and parse path. `edit_file` policy, preview, execution, and replay use `file_path`; the lock helper's legacy fallback does not authorize an invocation. Drain prior completions while waiting and use the batch cancellation token derived from the parent; cancel unstarted slots on interruption.
  4. Seed a batch-local state from committed tool evidence and the attachments carried by the request. For attachment-backed paths, apply the attachment at its position in that request and then apply any later, visible confirmed tool evidence for the path in order. Use the existing tool-result bindings or the accepted live slot identity. A reattached block from an earlier version cannot replace a newer committed baseline, and attachment-derived coverage cannot outlive the block or the edit chain that supports it. Apply accepted successful slot evidence before a conflicting successor preflights. Early results stay pending until reconciled to a final selected call. In `persist_slots` publish successful builtin evidence to session state only after its observed result has persisted with the existing binding, in slot order. Exclude discarded, synthetic, canceled, failed, and unpersisted results. Persistence failure discards uncommitted evidence.
  5. For `@file`, select the source before any `canonicalize` or read. Fully native sessions use the existing host attachment reader. Local workspaces with an editor-backed standalone source use that source's guarded text snapshot in preview phase. Remote workspaces omit host-backed attachment resolution; explicit `read_file` uses the authorized backend. Apply the existing UTF-8, size, range, and read-policy restrictions to the selected source. Derive the digest and returned ranges from the same bytes used by the attachment. Record evidence only after the original prompt or steer has persisted and the exact row carrying the block is included in a submitted model request. In `turn.rs` tie ordinary evidence to its prompt index; in `steer.rs` tie pending evidence to the committed interjection row. A missing row, budget failure, or skipped attachment contributes no coverage.
  6. Persist evidence only on observed successful builtin results. Test old display decoding and confirm evidence metadata does not enter model prompt text or rewrite tool display fields. Keep the 16 KiB truncation check authoritative for coverage.

- [ ] **Step 3.4: Verify and commit**

  Run `cargo test -p shell --lib` and the Task 3 cases in `crates/shell/tests/read_before_edit.rs`. Commit the preflight, ordering, and attachment changes after they pass.

### Task 4: Restore, Compact, Rewind, and Fork from Retained Evidence

**Files**

- Create `crates/shell/src/session/file_read_history.rs`. Modify `crates/shell/src/host.rs`, `crates/shell/src/session/{mod,tool_calls,turn,compact,rewind_cmd,commands,actor}.rs`, and `crates/shell/src/subagents/{factory,manager}.rs`.
- Use the existing `chat::ReplayHistoryBundle` from `crates/chat/src/{handle,identity_batch}.rs`. If needed, extend the existing committed-compaction or rewind return value in `crates/chat/src/{actor,handle,lib}.rs` to expose bindings corresponding to the exact retained items. Extend `crates/shell/tests/read_before_edit.rs`.

**Interfaces**

- `ensure_file_reads_restored(ctx: &TurnCtx, cancel: &CancellationToken)` is a single-flight initialization gate. A cold session starts pending, a new session starts ready and empty, and a fork initializes from its selected input before publication.
- `replay_file_reads(bundle: &ReplayHistoryBundle, cwd: &Path, workspace: Option<&WorkspaceIdentity>, path_mode: FileReadPathMode, mode: FileReadReplayMode) -> FileReadSnapshot` collects evidence in `Compact`, `Cold`, or `Fork` mode. Identity binding and metadata parsing perform no file reads. Legacy native key normalization may resolve a parent on the host; logical mode performs no host lookup.
- `rebuild_file_reads_from_history(ctx: &TurnCtx, bundle: &ReplayHistoryBundle, cancel: &CancellationToken)` compares candidate digests with currently permitted backend snapshots. Neither helper replaces live state until the complete operation succeeds.

- [ ] **Step 4.1: Add failing lifecycle regressions**

  - `cold_resume_first_batch_keeps_early_read` starts a cold session and finishes a newly streamed `read_file` before its same-batch edit preflight. The read survives initial restoration. Run an equivalent persisted-batch case.
  - `cold_resume_first_turn_keeps_file_mention` resumes with no historic evidence for the mentioned path; the first user attachment is actually submitted and authorizes the proper coverage. `cancelled_read_history_restore_is_retryable` pauses a historical backend read, cancels through the real turn token, and checks that no partial map or ready flag is published before a successful retry.
  - `compact_ignores_full_write_and_ranges_from_old_versions` combines a retained full write of v1 and a partial read of v2 plus complementary v1 ranges. The v2 entry remains partial after compact. Two surviving v2 ranges can still establish full coverage. Cover evicted reads, search-replace-only downgrading, and a replace that changes line positions.
  - `resume_does_not_promote_default_page_after_truncate` persists a default read of 1000 lines from a 1001-line file, then truncates the file offline to the exact historical page. For both metadata-bearing and legacy display results, resume leaves the file unread for overwrites. Also reject a zero-length slice of a nonempty file and malformed or truncated read output.
  - `replay_uses_observed_batch_binding_for_reused_call_id` builds two v4 batches with the same provider call ID plus a synthetic terminal result. Only the correctly bound selected observed successes contribute. Exclude unbound results in v4. `replay_ignores_edit_file_path_alias` proves a path-only legacy replace cannot advance the baseline.
  - `fork_all_excludes_request_only_file_mentions` gives a parent a full `@file` read visible only in its own request. The parent can use it in that request. An `all` child attempting a targeted edit or overwrite must read the file itself, including when the parent committed a targeted edit using the attachment before forking. Verify that a genuine committed full `read_file` survives the same fork.
  - `fork_all_excludes_uncommitted_reads_and_edits` stages a speculative read and an open edit across multiple assistant rows. The child's first call cannot rely on either path. A completed inherited read on another path survives, and `fork_turns="none"` starts ready and empty.
  - `rewind_rebuilds_only_committed_surviving_evidence` checks that a successful rewind clears future baselines, a rollback leaves the prior map intact, and an unconfirmed rewind cannot expose future proof. Cover an offline modification with unchanged size and an unchanged file after resume.

- [ ] **Step 4.2: Run the new lifecycle tests**

  Run the Task 4 cases in `cargo test -p shell --test read_before_edit` and unit cases in `cargo test -p shell --lib file_read_history`. Confirm failures against the missing lifecycle behavior.

- [ ] **Step 4.3: Implement history replay and lifecycle hooks**

  1. **Match observed successes.** Iterate selected entries and exact `ToolResultBinding` identities (batch ID, assistant offset, raw index, display ID, and provider call ID). Require `ToolResultSource::Observed` and a matching successful result. Legacy history without bindings may pair by provider ID within one unambiguous closed assistant batch. Never keep a session-wide map keyed solely by provider ID. When outcome is absent, require affirmative legacy success rather than treating a missing status as success. Reuse `EditFileArgs` and its existing matching/uniqueness behavior.
  2. **Prove versions and coverage.** For new results, verify the metadata version, workspace/key, outcome, operation type, range bounds and line count. Confirm a `read_file` interval agrees with the numbered model output when untruncated. Use only matching-version intervals and previously proven replace transitions. A `write_file` proves only its written digest. In compact mode, `edit_file` alone can keep its after digest for targeted edits, with empty coverage if its predecessor is absent. In fork mode such a result contributes no baseline because the child lacks the predecessor. For legacy results, require a successful typed `ReadDisplay` and numbered content consistent with `start_line` and `total_lines` before treating a read as full. Test the distinguishable text-empty and image/past-EOF cases. Infer legacy full write content only from valid builtin args and confirmed success. Replay legacy exact replacements only from a known full predecessor. If legacy read lines lost the terminal newline, carry the with/without-trailing-newline candidates through exact replay and require an unambiguous matching digest at reconciliation. Skip ambiguous legacy evidence.
  3. **Cold restore before work.** Initialize the root restore marker from the host's session open mode. Call `ensure_file_reads_restored` before regular or steer attachment evidence, before constructing a `StreamToolDispatcher`, and before standalone persisted-batch execution. Keep restoration out of `finish_batch`. Read only visible surviving chat history, cap candidate state at 4096, and use the real turn token and current read policy for backend reconciliation. Restore only full proof from a complete read or confirmed write and its valid edit chain. Drop partial, truncated, historical `@file`, and mismatched candidates. Report an absent candidate as unread on later edits. Report stale when a live baseline exists and its digest differs. The compact and fork paths can preserve same-version partial evidence they actually retain. Leave cold initialization pending on cancellation or read-history failure so a subsequent turn can retry.
  4. **Compact.** After confirmed `commit_compact`, replay the exact committed working tail with its bindings. Build coverage in chronological version order. Keep a replayed entry only if it agrees with the corresponding current in-memory version, or after cold reconciliation if no in-memory map has been initialized. A retained search-replace result can retain a matching baseline without granting full coverage. Drop proof whose source was removed. Preserve request-scoped attachment evidence only if its actual block is included in the rebuilt submitted request. Do not republish archived history or summaries as read evidence.
  5. **Rewind.** Rebuild after the chat rewind guard commits and the file rollback is confirmed. The rebuild source is the exact resulting history including its existing bindings. Replace state with matched, visible surviving proof. Preserve state if rollback succeeds and the original history remains authoritative. If transaction completion or proof reconciliation is uncertain after the history changed, invalidate old state and allow only reinitialization from the confirmed resulting history.
  6. **Fork.** Carry a consistent parent history bundle and committed state snapshot in `ForkSnapshot`. Build the child's initial items with the existing fork filter. Derive the inherited map by replaying only observed evidence whose source rows are retained in those actual child items, and intersect it with the parent's committed version. Track the parent-to-child row mapping through the existing fork history preparation so discarded or synthetic rows cannot supply evidence. Remove all unclosed edit targets in the current parent batch, using the parent's key mode and origin paths. Request-only attachment evidence never enters the fork snapshot; opaque steer text does not confer inherited coverage. For `ForkTurns::None` initialize empty. Install child state before `notify_created` or any handle publication. Preserve the existing history boundary and tool-result identity behavior.
  7. Test that all lifecycle hooks retain the `FileReadState` bound, preserve legitimate complete reads and edits, and keep previous state on canceled or failed candidate construction until the operation's own commit boundary requires invalidation.

- [ ] **Step 4.4: Verify and commit**

  Run `cargo test -p chat -p shell --lib` and `cargo test -p shell --test read_before_edit`. Commit lifecycle changes after those suites pass.

### Task 5: ACP, Policy, and End-to-End Verification

**Files**

- Extend `crates/shell/tests/read_before_edit.rs`, `crates/acp/tests/client_fs.rs`, and `crates/mcp/tests/write_admission.rs`.
- Update affected fixtures in `crates/shell/tests/{turn_loop,multiagent_acceptance}.rs` and `crates/acp/tests/{permission,subagents,remote_error_privacy_evidence}.rs`. Only update other existing tests when their unrelated setup relies on a blind edit.

- [ ] **Step 5.1: Add the remaining end-to-end regressions**

  - Assert unread, stale, and partial overwrites ask for zero permissions when the guard can verify under current policy, leave the file unchanged, and still fail in `accept_edits` and bypass modes. Use edit-deny or a combined deny rule for the `.env` policy-ordering test. Keep explicit `Read: Deny` plus permitted `Edit` as a separate confidentiality test.
  - Under `Read: Ask`, prove that the edit-only `write_file` request does not prompt for or acquire read access and cannot overwrite from an earlier baseline. For `edit_file`, verify that the exact scoped approval permits execution verification. If content changed while approval was pending, the execution check rejects and leaves the file intact.
  - Cover a native new file followed by chained edits; an existing full read plus same-length external mutation; touch-only; `bash` modification; re-read recovery; and siblings editing a shared file. Assert the tool outcome, permission-request count, and final bytes where applicable.
  - Exercise partial and full `@file`, multi-page reads, default 1000-line reads, and context truncation through real session entry points. Assert continued functionality after successful `/compact`, `/rewind` and `/resume`, including unchanged and externally changed files. The cold mismatch result may report unread when no baseline was restored; the live stale branch must report the stale reason.
  - `client_editor_authority_ignores_host_symlinks` uses ACP v1 with full read/write capabilities and a local workspace identity. Supply logical paths that alias on the host, verify neither receives the other's read baseline, and compare/edit only the client text. A local `@file` attachment uses the authorized editor buffer, and a change in that buffer after a read rejects as stale before permission.
  - `acp_split_reader_requires_disk_digest_match` runs ACP v1 read-only client capabilities with native edit fallback. Identical editor and disk content allows editing, divergent unsaved text rejects, and native conditional creation retains the create-only guarantee.
  - `client_and_mcp_missing_target_without_conditional_create_is_rejected` checks that missing targets in ACP v1 and the current MCP backend produce a clear unsupported result before permission and send no write RPC. Use the existing mock transports in the respective crate tests. Verify ACP v2 continues selecting its configured MCP or native backend.

- [ ] **Step 5.2: Adapt impacted existing tests**

  - Use `cargo test -p tools -p agent -p shell -p acp -p mcp -p tandrio` to identify fixtures that now take a different path. Preserve original assertions about permission, cancellation, or edit displays. Adjust scripted reads, mocked snapshot responses, and fixtures that rely on a capability the current protocol cannot provide.
  - Keep the path grant test exercising the existing seeded-file permission contract by adding a read of the seeded target before the write. Add reads before the `fork:none` child edit, ACP diff preview, and ACP live child edit. Keep the number of edit permission requests, hunk contents, and child permission isolation assertions.
  - For ACP privacy fixtures, inject errors at the intended stage after setting up a valid baseline when necessary. Keep sanitized error text and no-write assertions. Count the relevant requests by method or correlation identity if guard validation adds a read.

- [ ] **Step 5.3: Run full verification**

  Run `cargo test -p tools -p agent -p chat -p shell -p acp -p mcp -p tandrio`. Require the new regression names to appear in the expected targets, including native and unsupported remote creation, and resolve any baseline regressions. Run `cargo fmt --all -- --check` and `git diff --check`.

- [ ] **Step 5.4: Commit verified test changes**

  Stage only the test files changed for this work, including any affected targets outside shell and ACP, and commit after the verification commands succeed.
