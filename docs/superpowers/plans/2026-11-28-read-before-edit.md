# Exact edits, stale versions and full-file overwrites — Implementation Plan

> **Historical plan, superseded on 2026-12-17.** Follow [decision 30 and the current specification](../specs/2026-11-28-read-before-edit-design.md) for implementation and acceptance. An ordinary overwrite now requires a valid model-visible read or confirmed whole-file write and a matching normalized SHA-256 recomputed at every check. The full-coverage requirement, byte pagination, stat shortcut and related tests below describe the previous design.

**Goal**

Allow an exact `edit_file` without a prior read, enforce known versions for both tools, and require complete coverage for ordinary overwrites of existing text.

**Architecture**

Extend the existing `FileReadState`, tool evidence and history replay. Track the version that must be checked independently of the content available to the model. Build each batch from the request that generated its calls and apply confirmed mutations in order.

**Tech stack**

Rust workspace, `sha2`, `tokio`, `tokio-util`, `serde_json` and the existing native, ACP and MCP file backends.

**Spec**

[Approved design, 2026-12-12](../specs/2026-11-28-read-before-edit-design.md) · Implementation baseline `8ad84ec0`

This is an incremental plan. The guard, replay machinery, backend preconditions, permission ordering, attachment admission and test suites already exist. Checked steps describe implemented behavior and completed checks. At the baseline, tests required a read for first edits and accepted fresh same-batch reads for overwrites. Both expectations have changed.

## Global constraints

- Keep `edit_file.file_path`, `write_file.path` and `read_file.target_file`. Preserve exact matching, nonempty `old_string`, default uniqueness and explicit `replace_all=true`. No prior read or target-line coverage is required for a first exact edit.
- Deny forbidden operations before inspecting state or content. Keep explicit Read denial with permitted Edit as the existing confidential `write_file` path. Keep scoped Read approval and the existing protected-create rules. No automatic stale bypass or general force flag.
- Preserve `validate_edit_precondition` before preview and AUTO classification and recheck under the execution lock. Use `CheckRevision` with the verified snapshot's revision for ordinary updates and `CreateIfAbsent` for supported creates. Native publication is atomic. ACP v1 and MCP can check absence with the required capabilities and report `BestEffort`.
- Maintain 4,096 active baselines, bounded invalidation tracking, normalized SHA-256, no cached bodies, no new sidecar, unchanged `JSONL_SCHEMA_VERSION`, and backward-compatible result metadata. Never persist editor revision tokens or attachment bodies as evidence.
- Only confirmed, selected builtin calls with matching observed results may publish evidence. Exclude canceled, discarded, synthetic, failed, ambiguous and uncommitted results. Keep `ToolContext::new` usable for isolated callers.

## Review focus

| Risk | Required test |
| --- | --- |
| Eviction makes an old baseline look like a first edit | `evicted_version_requires_reread` in Task 1 |
| A same-batch read hides a change made by the user | `same_batch_read_cannot_refresh_stale_version` in Task 2 |
| A retained digest or clipped write argument grants full coverage | `compact_keeps_version_without_granting_coverage` in Task 3 |
| Byte offsets from equal normalized text describe different raw files | `byte_pages_do_not_mix_raw_versions` in Task 4 |
| An alternate spelling avoids a stale check after an atomic save | `native_alias_survives_file_replacement` in Task 5 |

## File map

| Area | Files |
| --- | --- |
| State, policy and tools | `crates/tools/src/{file_read_state,bridge,tool,lib,preview,presentation}.rs`, `crates/tools/src/implementations/{read_file,edit_file,write_file}.rs`, `crates/agent/src/prompt.rs` |
| Scheduling and request visibility | `crates/shell/src/session/{tool_calls,turn,steer,mentions}.rs`, `crates/protocol/src/request_payload.rs` |
| Restore and inheritance | `crates/shell/src/session/{file_read_history,compact,rewind_cmd,actor,commands}.rs`, `crates/shell/src/subagents/{factory,manager}.rs`, `crates/chat/src/{handle,history_items,actor,compact}.rs` |
| Identity and commit | `crates/tools/src/{paths,file_op_lock,rules}.rs`, `crates/tools/src/backends/{fs,native_fs}.rs`, `crates/acp/src/client_fs.rs`, `crates/mcp/src/workspace_backend.rs` |

### Task 1 — Allow first exact edits and retain stale protection

**Tests**

`crates/tools/tests/edit_tools.rs`, `crates/tools/src/file_read_state.rs`, `crates/agent/src/prompt.rs`, `crates/shell/tests/read_before_edit.rs`

- [x] Split `read_before_edit_rejects_unread_and_preserves_chained_writes` into overwrite and exact-edit cases. In a tracked context with `note` containing `old`, exercise the following transitions with the existing helpers.

  ```rust
  assert!(!overwrite(&ctx, "note", "wrong").await.ok);
  assert!(accept(&ctx, replace_note(&ctx, "old", "next").await).ok);
  assert!(!overwrite(&ctx, "note", "wrong").await.ok);
  fs::write(dir.path().join("note"), "next plus external").unwrap();
  let stale = replace_note(&ctx, "next", "last").await;
  assert!(!stale.ok && stale.prompt_text.contains("read_file"));
  assert_eq!(fs::read_to_string(dir.path().join("note")).unwrap(), "next plus external");
  ```

- [x] Add `first_edit_records_version_without_coverage` to the shell suite. Check the successful result metadata, consecutive exact edits, rejection of a subsequent overwrite, and stale rejection after an external modification that leaves the target unique. Test no match, two matches, explicit replace-all, matching outside a prior partial read, empty search text and missing targets.
- [x] Add `evicted_version_requires_reread`. Fill 4,096 entries, touch entry 0, insert entry 4,096 and verify entry 1 requires a new read. Exercise a second round of eviction beyond the marker budget. A genuinely new path still permits an exact edit. Preserve the existing LRU ordering and restore tests.
- [x] Run `cargo test -p tools --test edit_tools` and `cargo test -p tools --lib file_read_state`. Confirm the first exact edit and invalidation tests expose the old behavior.
- [x] In `crates/tools/src/file_read_state.rs`, distinguish `NeverRead`, `Tracked` and `Invalidated` at lookup. Carry invalidations through snapshots and replacement. Keep bounded markers for evicted keys. Where necessary, resolve uncertain misses against committed history in shell before validation. Unknown history must not silently grant first-edit status. Preserve `get` and `apply` access stamps.
- [x] In `validate_edit_precondition`, accept an existing `NeverRead` target for `EditOpKind::EditFile` and return `EditGuardError::Unread` for an ordinary overwrite. Return a verified snapshot and its revision. Under Read Ask allow first-edit preview deferral without reading protected bytes. Keep Read Deny, missing, cancellation, snapshot failure, partial overwrite and conditional creation branches distinct. Never turn an error into an untracked write.
- [x] In `EditFileTool::run`, emit confirmed `Replace` evidence even when no earlier entry exists. In `persist_slots`, publish the resulting digest with empty coverage on a first edit. Only a matching predecessor can convey full or safely retained partial coverage. Preserve existing revision, receipt, observer and quarantine checks.
- [x] Update the descriptions and `render_tools_section` with separate rules for the available tools. Replace the old blanket prompt assertion in `edit_prompt_tests`. Check read-only roles, edit-only roles and combined roles. Use the approved error templates from spec §6.
- [x] Re-run both tools suites, `cargo test -p agent --lib edit_prompt_tests` and `cargo test -p shell --test read_before_edit first_edit_records_version_without_coverage`. Verify named tests ran and passed.

### Task 2 — Make read coverage effective at the model request boundary

**Tests**

`crates/shell/tests/read_before_edit.rs`, inline tests in `tool_calls.rs` and `mentions.rs`

- [x] Add `same_batch_read_cannot_refresh_stale_version` for streamed and persisted calls. Submit v1 to the model, externally write v2, then generate a read and overwrite in one response. Assert `Stale` with `InvocationOutcome::Failed`, zero permission and classifier requests, and v2 intact. Repeat with an exact edit whose target still matches. Check the next captured request contains v2 before allowing a freshly generated retry.
- [x] Add `same_batch_read_does_not_complete_overwrite`. Exercise a first read and a final missing page. Both same-batch overwrites must fail with `PendingRead`. A prior complete and unchanged version and a confirmed write chain must still work. A first exact edit remains eligible even if preceded by a same-batch read.
- [x] Adapt `cold_resume_first_batch_keeps_early_read`, `partial_and_full_mentions_and_page_coverage` and `native_create_and_chained_edits_survive_touch_and_recover_after_bash`. Split the read and retry across model responses wherever the new read is necessary. Check actual request content as well as file bytes and permission counts.
- [x] Run `cargo test -p shell --test read_before_edit same_batch` and confirm premature acceptance on the baseline.
- [x] In `BatchFileReads` and `Coordinator::edit_ready`, keep the generating request's version and coverage separate from pending read results. Wait for earlier conflicts and cancel as today. A newly discovered version mismatch blocks prior proof immediately. A pending read cannot enlarge coverage or clear a stale or invalidated version. Apply confirmed writes and replacements in slot order.
- [x] In `persist_slots`, retain the observed binding for later projection. In `turn.rs`, `steer.rs` and `request_reads`, admit read evidence in the order of the actual submitted rows. Reconcile later confirmed edits so a delayed old read cannot replace the new version. Handle absent rows, failed submission, retries, discarded early calls and refusal exclusions. Keep only the attachment coverage present in the current request.
- [x] Exercise `@file` at 256 KiB and one byte over, a bounded range from a larger file, empty text, invalid ranges, omitted steer rows and filtered requests. Keep the entire returned selection or skip it. Verify that `grep`, shell generation and `cat` never confer overwrite coverage.
- [x] Run `cargo test -p shell --lib tool_calls::tests`, `cargo test -p shell --lib mentions::tests` and `cargo test -p shell --test read_before_edit`. Verify conflict ordering, independent paths and cancellation in both dispatch paths.

### Task 3 — Reconcile stale versions separately from model-visible coverage

**Tests**

`crates/shell/src/session/file_read_history/tests.rs`, `crates/shell/tests/read_before_edit.rs`, `crates/shell/tests/multiagent_acceptance.rs`

- [x] Add `compact_keeps_version_without_granting_coverage`. Keep a digest after the body leaves the working tail. An unchanged exact edit may proceed, an overwrite must fail, and an external change must block a still-matching exact edit. Repeat after cold reload. Update `compaction_drops_evicted_proof_even_when_rewind_keeps_its_rows` to check coverage and version independently.
- [x] Test complete 20,000-byte write arguments with a clipped display, a dropped 100,000-byte call and an explicitly budget-truncated call. Verify ownership, argument integrity and visible content directly. Only a valid complete write or an independent complete same-version proof can restore full coverage.
- [x] Add `resume_distinguishes_never_read_and_changed_versions` and run `cargo test -p shell --lib file_read_history` to demonstrate stale or evicted evidence being discarded. Cover digest-only first edits, offline changes, partial and truncated reads, reused call IDs, historical attachments and legacy final-newline ambiguity.
- [x] In `replay_file_reads` and `apply_call`, validate observed result origin, binding, key, operation, digest and line or byte boundaries. Validate numbered reads against actual result text. Require parseable write contents and a confirmed outcome. Reconstruct complete edits only from a verified predecessor. Keep a confirmed first edit's after-digest without inferring coverage.
- [x] In `compact_file_reads`, preserve current anti-staleness digests across successful compaction. Compute coverage solely from the committed working tail intersected with the current version. During cold restore, use verified surviving history for version or invalidation lookup and the visible working bundle for coverage. Archived or summarized content cannot supply overwrite permission. Initialize before attachment handling or dispatch. Cancellation leaves initialization retryable.
- [x] Rebuild both kinds of state on confirmed rewind, removing discarded future paths. Leave the previous state intact on rollback. For a full fork, derive the child's independent state from selected committed parent rows and versions. Exclude private attachment coverage and unclosed calls. For an empty fork allow a first exact edit while refusing an unproved overwrite. Preserve child permission isolation.
- [x] Re-run `cargo test -p shell --lib file_read_history`, `cargo test -p shell --test read_before_edit` and `cargo test -p shell --test multiagent_acceptance`. Check that no compressed summary, excluded turn, unbound result or other version supplies missing coverage.

### Task 4 — Page long UTF-8 text and explain missing coverage

**Tests**

`crates/tools/src/implementations/read_file.rs`, `crates/tools/tests/edit_tools.rs`, `crates/shell/tests/read_before_edit.rs`, `crates/shell/src/session/file_read_history/tests.rs`

- [x] Add `long_json_can_be_read_before_overwrite` with a 49,500-byte single-line JSON fixture. Read successive pages. Assert each model result fits 16 KiB, the cursor advances, the payloads reconstruct the original bytes, and overwrite becomes eligible only after the last page is visible.
- [x] Add `byte_pages_do_not_mix_raw_versions`. Exercise BOM, LF versus CRLF with equal normalized hashes, multibyte boundaries, gaps, duplicate and overlapping pages, mixed line and byte reads, edits between pages, EOF and non-UTF-8 files. Check compact and cold replay using retained and clipped pages.
- [x] Run `cargo test -p tools --lib read_file` and the new shell case. Confirm old line-only reads cannot complete the fixture.
- [x] Extend `ReadFileArgs` with optional `byte_offset` and `byte_limit`. A zero-based `byte_offset` selects byte mode. Accept an optional positive `byte_limit` and use the remaining output budget by default. Return the exclusive end as the next offset when more data remains. Keep line mode unchanged when both are omitted. Reject a byte limit without a byte offset, mixed selectors and invalid start boundaries. End on a UTF-8 boundary and provide a corrective error when no character fits. Include all framing in the output budget. Update affected argument literals, schema and classifier projection.
- [x] Extend read evidence with bounded raw byte ranges, raw length and raw digest. Keep the normalized digest for stale checks. Map complete line reads to provable spans from the same snapshot. Merge only compatible ranges. Preserve legacy decoding, reject unsupported metadata for coverage and validate actual returned bytes on replay. No partial page from a different raw version may fill a gap.
- [x] Implement the spec §6 error templates for live preflight and execution. Supply up to five missing intervals and a concrete next read using `target_file`. For a clipped single line, recommend byte mode. Keep policy denials free of file facts and preserve existing backend error sanitization. Invalid UTF-8 gets a format-specific error without a retry loop.
- [x] Re-run the read, edit, history and live shell suites. Verify 1,000-line defaults, negative line offsets, real empty files, past-EOF requests, image handling, actual model truncation and the unchanged attachment limit.

### Task 5 — Resolve native aliases and verify integrated behavior

**Tests**

`crates/tools/src/file_read_state.rs`, `crates/shell/tests/read_before_edit.rs`, `crates/acp/tests/client_fs.rs`, `crates/mcp/tests/write_admission.rs`

- [x] Add `native_alias_survives_file_replacement`. On a volume that resolves the spellings to the same entry, fully read `Foo.rs` and overwrite via `foo.rs` in the next response. Repeat with NFC and NFD. After external atomic replacement, an exact edit via either spelling must fail stale. On a sensitive volume check that two distinct files keep independent histories. Use a simulated backend for behavior unavailable on the test volume.
- [x] Run `cargo test -p shell --test read_before_edit native_alias` and verify the prior key mismatch on an insensitive volume. Include a negative permission case, concurrent aliases, parent-directory aliases and leaf symlink rejection.
- [x] Resolve the native directory entry through authorized no-follow access. Retain the stable path association when a file is replaced. Coordinate version keys, invalidations, conflict detection and locks. Validate the requested spelling against policy every time. Do not case-fold every path, merge solely by inode or consult the host for a logical backend.
- [x] Preserve `client_editor_authority_ignores_host_symlinks` and `acp_split_reader_requires_disk_digest_match`. Check unsaved editor buffers, split authority, no host reads for remote workspaces, supported conditional creation and rejection when capabilities are absent. Keep current ACP and MCP tests for an existing target appearing before the conditional write.
- [x] Verify default, Accept Edits, AUTO, cached approval and Bypass outcomes. Assert guard failures skip classification and prompting when verification is permitted. Keep actual denied operations separate from failed guards. Recheck after approval, same-size rewrites with restored mtime, touch-only changes, concurrent creation, cancellation and revision conflicts.
- [ ] Run `cargo test -p acp --test client_fs`, `cargo test -p mcp --test write_admission` and `cargo test -p tools -p protocol -p agent -p chat -p shell -p acp -p mcp -p tandrio`. Verify the expected tests ran and all passed. Run `cargo fmt --all -- --check` and `git diff --check`. Review changes to existing fixtures for preserved permission, concurrency and privacy assertions.
