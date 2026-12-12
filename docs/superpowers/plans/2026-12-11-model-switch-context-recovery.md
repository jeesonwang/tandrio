# Interactive Model Switch Context Recovery Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Prevent interactive root-session model switches (`/model <id>` and the Model Picker overlay) from overflowing a smaller target model's context window or carrying unconvertible cross-provider state by running an atomic preflight fit/compatibility check and, when needed, a single cancellable target-constrained compaction on the current model before committing the route switch.

**Architecture:** Factor wire-accurate provider-scoped token estimation, per-request output token capping, and discovered-window provenance into `protocol` and `sampler`; add explicit rewrite-applied reporting on `chat::CommittedCompaction` and reuse `ChatStateHandle::prepare_route_usage` (`RouteUsageAdmission`) as the atomic final-fit + `RouteItem` commit gate; build target budget/compatibility preflight, target-constrained single-pass compaction, and the `SwitchModelWithRecovery` actor state machine in `shell`; and wire `tandrio`'s root interactive `/model` and Model Picker flows to a non-blocking `PendingModelSwitch` state with live progress (`Preparing context for <target>…` / `Compacting…`), `Ctrl+C` cancellation, and exact completion/failure notices.

**Tech Stack:** Rust (2021 edition), Tokio async actors (`protocol`, `sampler`, `chat`, `shell`), Ratatui/Crossterm TUI (`tandrio`), `wiremock` & Unix `libc::openpty` + `vte` integration tests.

**Spec:** `docs/superpowers/specs/2026-12-11-model-switch-context-recovery-design.md`

---

## Global Constraints

Every task in this plan must uphold these non-negotiable invariants from the spec and workspace rules:

1. **Scope is root interactive switches only:** Only interactive root-session model switches (`/model <id>` and the Model Picker overlay in `crates/tandrio`) invoke `SwitchModelWithRecovery`. Keep `SessionHandle::set_route` unchanged for programmatic callers, sub-session spawns, reloads, and session resume. Keep `/model` disallowed in subagent views (`is_subagent_allowed_command` excludes `SlashCommand::Model`).
2. **Target window (`W`), max output (`O`), reserve (`R`), and strict budget (`B`) math:**
   - Never treat synthesized fallback defaults (`DEFAULT_CONTEXT_WINDOW = 256_000` when `!endpoint.context_window_overridden`, or `DEFAULT_MAX_COMPLETION_TOKENS = 8_192` when `!endpoint.max_completion_tokens_overridden`) as known values unless `SamplerHandle` / `SessionActor` has cached a positive discovered value for that route/model.
   - Never trigger an HTTP `/models` discovery call or block waiting on discovery inside the switch path.
   - If `W` is unknown (`None` or `0`), skip preflight fit checking and compaction (still run basic route validation, atomic route commit, and emit `ModelSwitchFitStatus::SkippedUnknownWindow`).
   - If `W = Some(w)` (`w > 0`) and `O = Some(o)` (`o > 0`) with `u64::from(o) >= w`, reject **before** compaction with `"invalid target window/max_completion_tokens configuration"`.
   - When `W = Some(w)` is valid: `floor_15 = ((u128::from(w) * 15) / 100) as u64`, `R = match O { Some(o) => u64::from(o).min(floor_15), None => floor_15 }`, and `B = w - R`.
3. **Target reading view, never old `TokenLedger`:** Never estimate target input `I` with `TokenLedger::effective_input_tokens` (which anchors to the old model's last provider usage). Always build a projected `ConversationRequest` for `target_scope` (non-excluded items, live `<environment_context>` applied if absent, `target_extension_context` attached, `protocol::filter_images_for_model(&items, target_accepts_images)`, target tool definitions) and measure `sampler::estimate_request_token_budget(&target_request).input_tokens()`.
4. **Summarizer runs on the current model; acceptance checks the target budget `B`:**
   - Summarization executes on the active (old) model's `SamplerHandle`, `provider_scope`, `context_window`, and `accepts_images`, capping output tokens with `request.max_output_tokens` so `SamplerActor` clamps `old_config.max_completion_tokens.min(cap)` (never sending target `O` if target `O > old_O`).
   - Stage fitting and `CompactCommitBudget` enforce strict `context_window: B` using the target reading-view estimator — **never** `B.max(candidate_tokens)`.
   - Run **at most one** summary pass per switch request (no outer retry loop).
5. **No silent loss of unconvertible cross-provider state:**
   - Never fabricate placeholder text (`[Backend tool call: ...]`) when `BackendToolCall.summary` is `None`.
   - Foreign `Reasoning` (`r.scope != target_scope`) alongside visible assistant text or `tool_calls` in the same turn is omitted on wire and direct-switch safe; a turn whose **only** assistant output is foreign `Reasoning` requires compaction and is convertible iff `r.display_text().is_some()` or `r.scope == current_scope` (in `Verbatim` stage).
   - Foreign `BackendToolCall` (`!(b.scope == target_scope && target_scope.backend == ApiBackend::Responses)`) cannot direct-switch without compaction; it is convertible iff `b.summary.as_deref().is_some_and(|s| !s.trim().is_empty())` or (`b.scope == current_scope && current_scope.backend == ApiBackend::Responses` in `Verbatim` stage).
   - Strip non-target-replayable `Reasoning` and `BackendToolCall` items from the retained target working tail while folding them into `summarizer_source`.
6. **Durability & `sampling_blocked` discipline:**
   - Pre-commit rejections leave history and active route untouched (`ModelUnchanged`).
   - Confirmed compaction followed by pre-write cancellation, late-notice overflow at the commit gate, or clean compensating `RouteItem` rollback leaves compacted history on the old route with `sampling_blocked == false` (`CompactedModelUnchanged`).
   - Any unconfirmed persistence/publication failure (`ChatError::PersistenceFailed`, `ChatError::ActorClosed`, `CompactOutcome::Unconfirmed`, `EndpointUpdateFailure::Unconfirmed`, failed compensating `RouteItem` rollback, or failed route refresh publication) sets `sampling_blocked = true` and returns `UnconfirmedSamplingBlocked`.
7. **Exact user-facing TUI strings:**
   - Progress while preparing / after compaction before commit (when target window is known locally): `Preparing context for <target>…` (`show_stop: true`), yielding to `Compacting…` while `SessionOperation::Compacting` is active.
   - Unknown window warning: `Target context window unknown; fit check skipped (next-turn overflow recovery remains active)`
   - Duplicate switch rejection: `Model switch already in progress`
   - Failure notices:
     - `Model unchanged: <reason>`
     - `Context compacted; model unchanged: <reason>`
     - `Model switch state unconfirmed; sampling paused: <reason>`
8. **Frugal Cargo discipline (`rust-dev` skill):** Run **one** Cargo command at a time, always scoped with `-p <crate>` and `--message-format short`, never `--release`, never `cargo clean`, and never override `CARGO_TARGET_DIR`.

---

## Review Focus

Reviewers and implementers must verify these 5 highest-risk boundary failure modes, each pinned by named tests in its owning task:

1. **Synthesized default `256_000` / `8_192` windows misread as known `W` or `O`:** `resolved_model_windows` fills omitted `context_window` with `256_000` (`context_window_overridden = false`) and omitted `max_completion_tokens` with `8_192` (`max_completion_tokens_overridden = false`). Treating `256_000` as known hides unknown-window warnings; treating `8_192` as known on a `4_096`-window model that omitted `max_completion_tokens` falsely triggers `O >= W` instead of computing `R = 614, B = 3_482`.
   - *Pinned by:* `budget_treats_unoverridden_defaults_as_unknown_and_small_window_omitted_max_output_as_valid` (Task 2) and `switch_skips_preflight_when_target_window_is_unoverridden_default` / `switch_uses_cached_discovered_window_without_network_call` (Task 3).
2. **Foreign `Reasoning` / `BackendToolCall` byte mispricing and `[Backend tool call: ...]` placeholder fabrication:** `sampler::estimate_request_token_budget` currently counts foreign `Reasoning` and `BackendToolCall` bytes that target encoders drop on the wire, and `project_fitted_compact_items` synthesizes `[Backend tool call: <kind>]` when `summary` is `None`.
   - *Pinned by:* `estimate_request_token_budget_matches_provider_scope_wire_omission` (Task 1), `target_compaction_rejects_summaryless_foreign_backend_tool_call_without_placeholder` (Task 2), and `switch_rejects_unconvertible_reasoning_only_and_summaryless_backend_tool_call_before_compaction` (Task 3).
3. **`ChatActor::commit_compact` returning `Ok(unchanged_receipt)` vs `Err(PersistenceFailed)`:** In `crates/chat/src/actor.rs`, `recover_committed_rewrite(...) -> Ok(false)` returns `Ok(unchanged_receipt)` without advancing `history_epoch` or rewriting disk, whereas post-rename/recovery failures return `Err(ChatError::PersistenceFailed(_))`. Treating `unchanged_receipt` as compacted would commit a route switch on uncompacted history; failing to set `sampling_blocked = true` on `Err(PersistenceFailed)` would allow sampling on unconfirmed disk state.
   - *Pinned by:* `commit_compact_sets_applied_false_when_rewrite_is_not_committed` (Task 2) and `switch_blocks_sampling_when_compaction_or_route_commit_is_unconfirmed` (Task 3).
4. **Late background task or subagent completion notice racing between compaction/preflight and `RouteItem` persistence:** A notice arriving right after `commit_compact` (or right after a direct-fit preflight check) can push tokens above `B`, while a notice arriving during `RouteItem` persistence must neither bypass `B` nor be dropped.
   - *Pinned by:* `switch_commit_gate_rejects_post_compaction_overflow_notice_and_preserves_queued_notice_during_append` (Task 3).
5. **TUI premature footer/picker mutation, hidden `Compacting…` label, or swallowed `Ctrl+C` while switching:** Footer and `rt.status` must remain on the old model and `OverlayKind::Model` must stay open until confirmed `Ok`; `TurnStatus::visible_line` must prefer `SessionOperation::Compacting` (`Compacting…`) over `UiOperation::SwitchingModel` while active; unknown-window switches must not flash `Preparing context for <target>…`; prompts submitted mid-switch must queue without premature turn start; and pressing `Ctrl+C` while `pending_model_switch` is active must cancel the switch and restore queued prompts.
   - *Pinned by:* `turn_status_prefers_compacting_over_switching_model_and_restores_preparing_after`, `picker_closes_only_after_confirmed_switch_and_stays_open_on_error`, `ctrl_c_cancels_pending_switch_and_prompts_queue_while_switching`, and `crates/tandrio/tests/model_switch_pty.rs` (Task 4).

---

## File Structure

| Action | File | Single Responsibility |
| --- | --- | --- |
| Modify | `crates/protocol/src/conversation.rs` | Add transient `max_output_tokens: Option<u32>` field to `ConversationRequest`. |
| Modify | `crates/protocol/src/request_payload.rs` | Add `RequestBuilder::set_max_output_tokens` and preserve `max_output_tokens` on `RequestPayload`. |
| Modify | `crates/sampler/src/budget.rs` | Make `TokenEstimateBuilder` respect `request.provider_scope` wire replay rules for `Reasoning` and `BackendToolCall`. |
| Modify | `crates/sampler/src/models.rs` | Report per-field discovery provenance (`ModelCapabilities` applied flags) when `/models` discovery populates non-overridden windows. |
| Modify | `crates/sampler/src/handle.rs` | Track `context_window_discovered` and `max_completion_tokens_discovered` on `RuntimeSamplerSnapshot` and expose `SamplerHandle::discovered_windows()`. |
| Modify | `crates/sampler/src/actor.rs` | Clamp `config.max_completion_tokens` with `request.max_output_tokens` before `resolve_output_budget` in `spawn_request`, and propagate discovered-window flags into runtime sync. |
| Modify | `crates/chat/src/lib.rs` | Add `pub applied: bool` to `CommittedCompaction`. |
| Modify | `crates/chat/src/actor.rs` | Populate `applied: true` on `committed_receipt` and `applied: false` on `unchanged_receipt` in `commit_compact`. |
| Create | `crates/shell/src/session/model_switch.rs` | Target budget/reserve math (`W`/`O`/`R`/`B`), target reading-view projection, cross-provider compatibility & irreducible skeleton pre-check, public switch result/error types, and `SessionActor::run_switch_model_with_recovery`. |
| Modify | `crates/shell/src/session/compact.rs` | Add `TargetCompactionSpec` + `compact_chat_for_target` (active-model summarizer with `max_output_tokens` cap, `Verbatim` current-scope retention without `[Backend tool call: ...]` placeholder fabrication, target-tail stripping of incompatible items, single-pass enforcement, `committed.applied` check, and strict `B` commit budget). |
| Modify | `crates/shell/src/session/commands.rs` | Add `SessionCommand::SwitchModelWithRecovery`. |
| Modify | `crates/shell/src/session/handle.rs` | Add `SessionHandle::switch_model_with_recovery`. |
| Modify | `crates/shell/src/session/actor.rs` | Cache discovered `(route_name, model_id)` windows when `note_runtime_windows` observes discovered sampler windows, and dispatch `SessionCommand::SwitchModelWithRecovery` across all actor mailbox loops. |
| Modify | `crates/shell/src/session/mod.rs` | Declare `mod model_switch;` and re-export `ModelSwitchError`, `ModelSwitchFitStatus`, `ModelSwitchSuccess` (plus `#[cfg(any(test, feature = "test-support"))]` test hooks). |
| Modify | `crates/shell/src/lib.rs` | Re-export `ModelSwitchError`, `ModelSwitchFitStatus`, `ModelSwitchSuccess` (and `test-support` model-switch pause hooks). |
| Create | `crates/shell/tests/model_switch_recovery.rs` | End-to-end `shell` actor integration tests covering spec Acceptance Criteria #1–#17 and #20. |
| Modify | `crates/tandrio/src/ui/snapshots.rs` | Remove `Copy` from `UiOperation` and add `UiOperation::SwitchingModel { target: String }`. |
| Modify | `crates/tandrio/src/tui/turn_status.rs` | Update `ui_operation_style(&UiOperation)` and let `SessionOperation::Compacting` take precedence while `UiOperation::SwitchingModel` is active, falling back to `Preparing context for <target>…` (`show_stop: true`) before/after compaction. |
| Modify | `crates/tandrio/src/session_ui/runtime.rs` | Hold `pending_model_switch: Option<PendingModelSwitch>` on `SessionRuntime` and expose busy/status/cancellation helpers. |
| Modify | `crates/tandrio/src/session_ui/overlay_build.rs` | Split `apply_model_id` into `start_model_switch` (non-blocking) + `finish_model_switch`, keeping `handle_model_command` async-compatible; reject concurrent switches (including bare `/model`), skip `UiOperation::SwitchingModel` when target window is unknown locally, and defer `StatusSnapshot`/footer/picker updates until confirmed completion. |
| Modify | `crates/tandrio/src/session_ui/commands.rs` | Route `/model` (bare & `<id>`), prompt/image-prompt/skill `busy` queuing, and `/effort` checks cleanly while `pending_model_switch.is_some()`. |
| Modify | `crates/tandrio/src/session_ui/input.rs` | Include `pending_model_switch.is_some()` in `root_outstanding` (`InputEvent::CtrlC`), `subagent_submit_blocked_reason`, and `/rewind` / `/fork` guards so `Ctrl+C` dispatches `SessionCommand::Cancel` and restores newly queued prompts. |
| Modify | `crates/tandrio/src/session_ui/session_ops.rs` | Clone `request.operation` when constructing `SessionReplacePhase::WaitingForOperation` (due to `!Copy` `UiOperation`) and include `pending_model_switch.is_some()` in `session_busy`, `cancellable_busy`, and `ctrl_c_work_outstanding`. |
| Modify | `crates/tandrio/src/session_ui/event_loop.rs` | Poll `pending_model_switch` in `tokio::select!`, clear `UiOperation::SwitchingModel`, run `finish_model_switch` + `maybe_clear_idle_cancelling`, close `OverlayKind::Model` only on `Ok`, and display exact warning/error notices via `model_notice`. |
| Modify | `crates/tandrio/src/session_ui/mod.rs` | Update existing `SetRoute` test doubles and `handle_model_command` test callers for `SwitchModelWithRecovery` and `PendingModelSwitch`. |
| Modify | `crates/tandrio/src/session_ui_tests.rs` | Update exhaustive `match cmd` test doubles for `SessionCommand::SwitchModelWithRecovery`, and add runtime tests for picker state, progress transitions, prompt queueing, duplicate-switch rejection, unknown-window warning, `Ctrl+C` cancellation, and subagent `/model` rejection. |
| Create | `crates/tandrio/tests/model_switch_pty.rs` | Real Unix PTY (`libc::openpty` + `vte` + `wiremock`) end-to-end test driving interactive `tandrio` through `/model` compaction recovery and a subsequent turn on the smaller target model. |

---

### Task 1: Scoped Token Estimation, Per-Request Output Cap, and Discovered-Window Provenance (`protocol` + `sampler`)

**Files:**
- Modify: `crates/protocol/src/conversation.rs`
- Modify: `crates/protocol/src/request_payload.rs`
- Modify: `crates/sampler/src/budget.rs`
- Modify: `crates/sampler/src/models.rs`
- Modify: `crates/sampler/src/handle.rs`
- Modify: `crates/sampler/src/actor.rs`

**Interfaces:**
- Consumes:
  - `protocol::ProviderScope`, `protocol::ApiBackend`, `protocol::ConversationItem` (`crates/protocol/src/conversation.rs`)
  - Wire omission rules in `encode_responses` (`crates/protocol/src/conversation/responses.rs`), `encode_messages` (`crates/protocol/src/conversation/messages.rs`), and `encode_chat_completions` (`crates/protocol/src/conversation/chat_completions.rs`)
- Produces:
  - `ConversationRequest::max_output_tokens: Option<u32>` (`#[serde(default, skip_serializing, skip_deserializing)]`) in `crates/protocol/src/conversation.rs`
  - `RequestBuilder::set_max_output_tokens(&mut self, max_output_tokens: Option<u32>)` and `RequestPayload::max_output_tokens(&self) -> Option<u32>` in `crates/protocol/src/request_payload.rs`
  - Scoped `sampler::estimate_request_token_budget(&ConversationRequest) -> RequestTokenEstimate` matching `request.provider_scope` wire replay in `crates/sampler/src/budget.rs`
  - `SamplerHandle::discovered_windows(&self) -> (Option<u64>, Option<u32>)` in `crates/sampler/src/handle.rs` (returns `Some(window)` / `Some(max_out)` only when `/models` discovery or `test_set_runtime_windows` actually populated a non-overridden value)

- [ ] **Step 1: Write failing unit tests in `crates/sampler/src/budget.rs` and `crates/sampler/src/actor.rs`**

Add three targeted unit tests:
1. `estimate_request_token_budget_matches_provider_scope_wire_omission` in `crates/sampler/src/budget.rs`:
   - Build a conversation containing:
     - a large `ConversationItem::Reasoning` (e.g., 16 KB `encrypted_content` and 4 KB `text`) stamped with OpenAI `Responses` `ProviderScope`,
     - a large `ConversationItem::BackendToolCall` (e.g., 16 KB `raw_payload`) stamped with the same OpenAI `Responses` `ProviderScope`,
     - and a normal `User` + `Assistant` exchange.
   - Assert that estimating with a foreign Anthropic `Messages` `ProviderScope` (or a different `Responses` origin scope) produces the **exact same** `input_tokens()` as the conversation without those foreign `Reasoning` and `BackendToolCall` items.
   - Assert that estimating with a matching `ChatCompletions` `ProviderScope` counts `Reasoning.text` (when non-empty) and ignores `Reasoning.encrypted_content` and `BackendToolCall`.
   - Assert that estimating with the matching `Responses` `ProviderScope` counts both `Reasoning` and `BackendToolCall`.
2. `spawn_request_clamps_output_budget_to_request_max_output_tokens` in `crates/sampler/src/actor.rs`:
   - Configure a mock `ChatCompletions` (or `Messages`) endpoint on `wiremock` with `SamplerConfig { context_window: 32_000, max_completion_tokens: 4_096, .. }`.
   - Submit two requests through `SamplerHandle`: one with `builder.set_max_output_tokens(Some(768))` and one with `builder.set_max_output_tokens(Some(16_384))`.
   - Inspect the captured HTTP JSON bodies (`max_completion_tokens` / `max_tokens`): assert the first sends `768` and the second clamps to `4_096` (never exceeding the active sampler's `4_096`).
3. `sampler_handle_tracks_discovered_window_provenance_separately_from_defaults` in `crates/sampler/src/actor.rs`:
   - Spawn a `SamplerHandle` with `context_window = DEFAULT_CONTEXT_WINDOW`, `context_window_overridden = false`, `max_completion_tokens = DEFAULT_MAX_COMPLETION_TOKENS`, `max_completion_tokens_overridden = false`, and `model_discovery = false`: assert `handle.discovered_windows() == (None, None)`.
   - Spawn another `SamplerHandle` against a `wiremock` `/models` endpoint returning `{"data": [{"id": "m", "context_window": 256000, "max_output_tokens": 4096}]}` with `model_discovery = true` and both `*_overridden = false`: once discovery finishes, assert `handle.discovered_windows() == (Some(256_000), Some(4_096))` (proving even a `256_000` discovered window is distinguished from an undiscovered fallback default) and that switching to a new route without discovery resets `discovered_windows()` to `(None, None)`.

- [ ] **Step 2: Run targeted `sampler` tests to verify failure**

Run:
```bash
cargo test -p sampler estimate_request_token_budget_matches_provider_scope_wire_omission --message-format short
```
Expected: FAIL to compile (`set_max_output_tokens` / `discovered_windows` missing or foreign-scope assertion fails in `budget.rs`).

- [ ] **Step 3: Implement `max_output_tokens`, scoped token estimation, and discovered-window provenance**

1. **`crates/protocol/src/conversation.rs` & `crates/protocol/src/request_payload.rs`:**
   - Add `#[serde(default, skip_serializing, skip_deserializing)] pub max_output_tokens: Option<u32>` to `ConversationRequest` (initialized to `None` in `ConversationRequest::new`).
   - Add `pub fn set_max_output_tokens(&mut self, max_output_tokens: Option<u32>)` on `RequestBuilder` (`self.inner.max_output_tokens = max_output_tokens;`) and `pub fn max_output_tokens(&self) -> Option<u32>` on `RequestPayload` (`self.as_request().max_output_tokens`).
2. **`crates/sampler/src/budget.rs`:**
   - Pass `&request.provider_scope` into `TokenEstimateBuilder::add_item(&mut self, item: &ConversationItem, request_scope: &ProviderScope)`:
     - `ConversationItem::Reasoning(r)`:
       - If `&r.scope != request_scope`: omit completely (`return`), matching all three wire encoders.
       - If `request_scope.backend == ApiBackend::ChatCompletions`: only count `r.text` when `!r.text.trim().is_empty()` (`add_bytes(r.text.len())`).
       - Otherwise (`Responses` or `Messages` with matching scope): count `r.text`, `r.summary`, `r.encrypted_content`, and `r.signature` as today.
     - `ConversationItem::BackendToolCall(b)`:
       - Count `b.kind` and `b.raw_payload` **only** when `request_scope.backend == ApiBackend::Responses && &b.scope == request_scope`; otherwise omit.
3. **`crates/sampler/src/models.rs`, `crates/sampler/src/handle.rs`, `crates/sampler/src/actor.rs`:**
   - Keep `SamplerConfig`'s public struct fields unchanged so external struct literals stay intact. Instead:
     - Have `apply_discovered_model_capabilities_with_client` in `crates/sampler/src/models.rs` return `ModelCapabilities` (`Option<u64>`, `Option<u32>`, `Option<bool>`) and pass `discovered_windows: (Option<u64>, Option<u32>)` in `SamplerCommand::DiscoveryFinished`.
     - Store `discovered_context_window: Option<u64>` and `discovered_max_completion_tokens: Option<u32>` on `RuntimeSamplerSnapshot` in `crates/sampler/src/handle.rs`, cleared to `(None, None)` whenever `UpdateEndpoint` / `UpdateModel` changes the active route/model, populated in `DiscoveryFinished` when `!current.context_window_overridden` / `!current.max_completion_tokens_overridden`, and set in `SamplerHandle::test_set_runtime_windows` when `!runtime.context_window_overridden` / `!runtime.max_completion_tokens_overridden`.
     - Expose `pub fn discovered_windows(&self) -> (Option<u64>, Option<u32>)` on `SamplerHandle`.
   - In `crates/sampler/src/actor.rs::spawn_request`, before calling `resolve_output_budget`, apply:
     ```rust
     if let Some(cap) = request.max_output_tokens().filter(|&cap| cap > 0) {
         config.max_completion_tokens = config.max_completion_tokens.min(cap);
     }
     ```

- [ ] **Step 4: Run `protocol` and `sampler` test suites to verify pass**

Run (one command at a time):
```bash
cargo test -p protocol --message-format short
```
```bash
cargo test -p sampler --message-format short
```
Expected: PASS with 0 failures and 0 warnings.

- [ ] **Step 5: Commit Task 1**

Run:
```bash
git add crates/protocol/src/conversation.rs crates/protocol/src/request_payload.rs crates/sampler/src/budget.rs crates/sampler/src/models.rs crates/sampler/src/handle.rs crates/sampler/src/actor.rs
git commit -m "feat(sampler): scope token estimates, cap request output tokens, and track discovered windows"
```

---

### Task 2: Target Budget/Compatibility Core, `CommittedCompaction.applied`, and Target-Constrained Compaction (`chat` + `shell`)

**Files:**
- Modify: `crates/chat/src/lib.rs`
- Modify: `crates/chat/src/actor.rs`
- Create: `crates/shell/src/session/model_switch.rs`
- Modify: `crates/shell/src/session/compact.rs`
- Modify: `crates/shell/src/session/mod.rs`

**Interfaces:**
- Consumes:
  - `ConversationRequest::max_output_tokens`, `RequestBuilder::set_max_output_tokens` (Task 1)
  - `sampler::estimate_request_token_budget` (Task 1)
  - `chat::CompactCommitBudget`, `chat::is_compactable`, `chat::last_turn_anchor_index`, `chat::CONTINUATION_PREFIX`
- Produces:
  - `CommittedCompaction::applied: bool` in `crates/chat/src/lib.rs` (`true` iff rewrite committed to disk and memory; `false` when `recover_committed_rewrite` returned `Ok(false)`)
  - Pure preflight & reading-view API in `crates/shell/src/session/model_switch.rs`:
    ```rust
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ModelSwitchFitStatus {
        NoOp,
        DirectFit,
        Compacted,
        SkippedUnknownWindow,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ModelSwitchSuccess {
        pub route_name: String,
        pub model_id: String,
        pub fit_status: ModelSwitchFitStatus,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ModelSwitchError {
        ModelUnchanged { reason: String },
        CompactedModelUnchanged { reason: String },
        UnconfirmedSamplingBlocked { reason: String },
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum TargetBudgetResolution {
        UnknownWindow,
        InvalidConfig,
        Known {
            window: u64,
            max_output: Option<u32>,
            reserve: u64,
            budget: u64,
        },
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum TargetPreflightDecision {
        UnknownWindow,
        DirectFit { input_tokens: u64, budget: u64 },
        NeedsCompaction {
            input_tokens: u64,
            budget: u64,
            min_skeleton_tokens: u64,
            summary_token_cap: u32,
            require_verbatim_current_scope: bool,
        },
        Reject { reason: String },
    }
    ```
  - `pub(crate) struct TargetCompactionSpec<'a>` and `pub(crate) async fn compact_chat_for_target(...) -> Result<CompactOutcome, ChatError>` in `crates/shell/src/session/compact.rs`:
    ```rust
    pub(crate) struct TargetCompactionSpec<'a> {
        pub target_scope: &'a protocol::ProviderScope,
        pub target_accepts_images: bool,
        pub target_budget_tokens: u64,
        pub summary_token_cap: u32,
        pub require_verbatim_current_scope: bool,
    }
    ```

- [ ] **Step 1: Write failing tests for `CommittedCompaction.applied`, target budget/compatibility preflight, and target-constrained compaction**

1. In `crates/chat/src/actor.rs` (`mod tests`), add `commit_compact_sets_applied_false_when_rewrite_is_not_committed`:
   - Inject a pre-rename rewrite fault via `crate::persist::fault` (matching existing `commit_compact` persistence tests) so `recover_committed_rewrite` returns `Ok(false)`.
   - Assert `commit_compact` returns `Ok(receipt)` with `receipt.applied == false` and `receipt.epoch == snapshot.history_epoch`, whereas a normal `commit_compact` returns `receipt.applied == true` and `receipt.epoch > snapshot.history_epoch`.
2. In `crates/shell/src/session/model_switch.rs` (`#[cfg(test)] mod tests`), add unit tests:
   - `budget_treats_unoverridden_defaults_as_unknown_and_small_window_omitted_max_output_as_valid`:
     - Unoverridden `256_000` / `8_192` with no discovered override -> `TargetBudgetResolution::UnknownWindow`, and explicit `W == 0` -> `TargetBudgetResolution::UnknownWindow`.
     - Explicit `W = 4_096` (`context_window_overridden = true`) + unoverridden `max_completion_tokens = 8_192` (`max_completion_tokens_overridden = false`, no discovered `O`) -> `Known { window: 4_096, max_output: None, reserve: 614, budget: 3_482 }` (NOT `InvalidConfig`!).
     - Explicit `W = 4_096, O = 4_096` or `W = 4_096, O = 8_192` (`max_completion_tokens_overridden = true`) -> `TargetBudgetResolution::InvalidConfig`.
     - Explicit `W = 128_000, O = 16_384` -> `reserve = 16_384, budget = 111_616`; `W = 32_000, O = 16_000` -> `reserve = 4_800, budget = 27_200`; `W = 32_000, O = None` -> `reserve = 4_800, budget = 27_200`; `W = 32_768, O = None` -> `reserve = 4_915, budget = 27_853` (integer floor boundary).
     - Exact fit boundary: `I == B` -> `DirectFit`; `I == B + 1` -> `NeedsCompaction`.
   - `target_reading_view_applies_target_image_filtering_and_excluded_turns`:
     - Verify `target_accepts_images = false` strips image token weight via `protocol::filter_images_for_model(&items, false)` (returning `omitted: true` while leaving persisted image items untouched), `target_accepts_images = true` counts image tokens, `excluded_prompt_indexes` turns are omitted, and an artificially tiny old-model `TokenLedger` (`last_input_tokens`) does **not** mask a large projected `target_reading_view`.
   - `preflight_classifies_cross_provider_reasoning_and_backend_tool_calls_and_irreducible_skeleton`:
     - Foreign `Reasoning` alongside non-empty `Assistant` text with `I <= B` -> `DirectFit`.
     - Sole-output foreign `Reasoning` with `display_text().is_some()` -> `NeedsCompaction { require_verbatim_current_scope: false, .. }`.
     - Sole-output foreign `Reasoning` with `display_text().is_none()` and `r.scope == current_scope` -> `NeedsCompaction { require_verbatim_current_scope: true, .. }`.
     - Sole-output foreign `Reasoning` with `display_text().is_none()` and `r.scope != current_scope` -> `Reject`.
     - Foreign `BackendToolCall` with `summary: Some("ran web search")` -> `NeedsCompaction { require_verbatim_current_scope: false, .. }`.
     - Foreign `BackendToolCall` with `summary: None` and `b.scope == current_scope && current_scope.backend == ApiBackend::Responses` -> `NeedsCompaction { require_verbatim_current_scope: true, .. }`.
     - Foreign `BackendToolCall` with `summary: None` from a non-current scope -> `Reject`.
     - Non-compactable history (`!is_compactable(&items)`, including empty startup `[System]`) with `I > B` -> `Reject`.
     - Compactable history whose minimal irreducible target skeleton (`System` + `extension_context` + `tool_defs` + live `<environment_context>` + `<fork_context>` if present + latest turn anchor + `CONTINUATION_PREFIX` + `500`-char minimum summary seed) exceeds `B` -> `Reject`.
3. In `crates/shell/src/session/compact.rs` (`#[cfg(test)] mod tests`), add unit tests:
   - `target_compaction_rejects_summaryless_foreign_backend_tool_call_without_placeholder`:
     - Verify target-constrained stage preparation keeps `current_scope` `Reasoning` and `BackendToolCall` in `Verbatim` when `require_verbatim_current_scope` is true, refuses to fall back to `Fitted`/`Lossy` (never synthesizing `"[Backend tool call: ...]"` when `summary.is_none()`), and strips non-target-replayable `Reasoning` and `BackendToolCall` items from the assembled target history while folding them into `summarizer_source`.

- [ ] **Step 2: Run targeted `chat` and `shell` unit tests to verify failure**

Run (one command at a time):
```bash
cargo test -p chat commit_compact_sets_applied_false_when_rewrite_is_not_committed --message-format short
```
```bash
cargo test -p shell budget_treats_unoverridden_defaults_as_unknown --message-format short
```
Expected: FAIL (`CommittedCompaction.applied` and `model_switch` module do not exist yet).

- [ ] **Step 3: Implement `CommittedCompaction.applied`, `model_switch.rs` preflight core, and `compact_chat_for_target`**

1. **`crates/chat/src/lib.rs` & `crates/chat/src/actor.rs`:**
   - Add `pub applied: bool` to `CommittedCompaction`.
   - Set `applied: true` on `committed_receipt` and `applied: false` on `unchanged_receipt` in `crates/chat/src/actor.rs::commit_compact`.
2. **`crates/shell/src/session/model_switch.rs` (Part A — pure budget, reading view, compatibility, and skeleton preflight):**
   - Implement `resolve_target_budget(endpoint: &SamplerConfig, discovered: (Option<u64>, Option<u32>)) -> TargetBudgetResolution`:
     - `known_w`: `if endpoint.context_window_overridden { (endpoint.context_window > 0).then_some(endpoint.context_window) } else { discovered.0.filter(|&w| w > 0) }`.
     - `known_o`: `if endpoint.max_completion_tokens_overridden { (endpoint.max_completion_tokens > 0).then_some(endpoint.max_completion_tokens) } else { discovered.1.filter(|&o| o > 0) }`.
     - Return `UnknownWindow` when `known_w.is_none()`, `InvalidConfig` when `known_o.is_some_and(|o| u64::from(o) >= w)`, else `Known { window: w, max_output: known_o, reserve, budget: w - reserve }`.
   - Implement `estimate_target_reading_view_tokens(items: &[ConversationItem], environment: &str, extension_context: &str, tool_defs: &[ToolSpec], target_scope: &ProviderScope, target_accepts_images: bool) -> (u64, bool)`:
     - Clone `items` into a working `Vec<ConversationItem>`, call `protocol::apply_environment_context(&mut working, environment.to_owned())` if no `<environment_context>` item is present, call `chat::attach_extension_context(&mut working, extension_context)`, unpack `let protocol::ImageFilter { items: filtered, omitted } = protocol::filter_images_for_model(&working, target_accepts_images)`, construct `ConversationRequest::new(target_scope.clone(), filtered, tool_defs.to_vec())`, and return `(sampler::estimate_request_token_budget(&req).input_tokens(), omitted)`.
   - Implement cross-provider turn inspection over non-excluded items:
     - Group each assistant turn (consecutive `Reasoning` / `Assistant` / `BackendToolCall` items between user/anchor boundaries) to detect whether a foreign `Reasoning(r)` (`r.scope != *target_scope`) is accompanied by a non-empty `Assistant` message (`!a.content.trim().is_empty() || !a.tool_calls.is_empty()`) or stands alone, and inspect every `BackendToolCall(b)` where `!(b.scope == *target_scope && target_scope.backend == ApiBackend::Responses)`.
     - Classify each turn item into `Compatible`, `RequiresCompaction { verbatim_only: bool }`, or `Incompatible { reason: String }` per Global Constraint #5.
   - Implement minimal irreducible post-compaction target skeleton estimation matching `compact_full_replace`:
     - Build the minimal post-compaction skeleton over non-excluded `items`: extract `anchor_slice` starting from `last_turn_anchor_index(items)` (or full history when `!is_compactable`), run `chat::assemble_compacted_history_with(items, &"x".repeat(500), CompactAssembleOptions { tail_token_budget: 0, extra_reminders: Vec::new() })` -> `chat::drop_working_tail(...)` -> `chat::overlay_live_envelope(..., items)` -> `protocol::apply_environment_context(..., environment)` (so `System`, `SessionMeta`, `<fork_context>`, live `<environment_context>`, latest turn anchor, non-keepable post-anchor items, and `CONTINUATION_PREFIX` + `500`-char minimum summary seed are exact), and measure it with `estimate_target_reading_view_tokens`.
     - If the latest turn anchor slice itself contains an unconvertible foreign item that cannot be stripped without leaving an empty/orphan turn, or if `min_skeleton_tokens > B`, return `TargetPreflightDecision::Reject`.
     - Compute `summary_token_cap` from the skeleton without the 500-char seed: `let remaining = budget.saturating_sub(base_skeleton_without_seed_tokens); remaining.clamp(128, u64::from(u32::MAX)) as u32` (rejecting before compaction if `remaining < 128`).
   - Implement `verify_final_target_fit(...) -> Result<bool, String>` returning `Ok(omitted)` (whether target omitted any images) when `tokens <= B` and no incompatible foreign state remains, or `Err(reason)`.
3. **`crates/shell/src/session/compact.rs`:**
   - Check `if !committed.applied` right after `ctx.chat.commit_compact(...).await?` in both standard and target-constrained compaction: return `Ok(CompactOutcome::Failed { message: "compaction persistence failed before commit".into(), kind: CompactFailKind::Transient })` without advancing `ctx.events.set_history_epoch` or emitting `CompactionSummary` / `CompactionCompleted`.
   - Add `compact_chat_for_target` (sharing `compact_chat` / `compact_full_replace` internals via `Option<TargetCompactionSpec<'_>>`):
     - **Active-model execution:** Summarizer requests still use `ctx.provider_scope`, `ctx.sampler.context_window()`, and `ctx.accepts_images`. Append a concise target-budget instruction (`format!("\n\nKeep the summary concise and within approximately {} tokens.", spec.summary_token_cap)`) to the summarizer user prompt and call `request.set_max_output_tokens(Some(spec.summary_token_cap))`.
     - **`Verbatim` current-scope retention & no fabricated placeholders:** When `target_spec` is `Some(spec)`:
       - In `CompactInputStage::Verbatim`, keep `ConversationItem::Reasoning(r)` when `r.scope == ctx.provider_scope` (or `r.display_text().is_some()` projected as text if foreign to `ctx.provider_scope`) and keep `ConversationItem::BackendToolCall(b)` when `b.scope == ctx.provider_scope && ctx.provider_scope.backend == ApiBackend::Responses` (or project `b.summary` text when non-empty).
       - If `spec.require_verbatim_current_scope` is `true`, do **not** advance `stage` to `Fitted` or `Lossy` (because `Fitted`/`Lossy` would drop summaryless/encrypted items); if `Verbatim` overflows the active model's window, fail cleanly with `CompactFailKind::Size`.
       - In `Fitted` / `Lossy` under `target_spec.is_some()`, never synthesize `"[Backend tool call: ...]"` when `b.summary` is `None` or whitespace-only.
     - **Target-safe working tail & single-pass notice budget:**
       - Strip any foreign `BackendToolCall` and any sole-turn foreign `Reasoning` from `tail_source` (and ensure any post-anchor notices that cannot fit inside `spec.target_budget_tokens` alongside the skeleton are excluded from initial `retained_notices` up front so they are folded into `summarizer_source` during the **single** summary pass).
       - Do **not** loop for a second summary pass when `target_spec.is_some()`: if `!lost_notices.is_empty()` after fitting to `spec.target_budget_tokens`, return `Ok(CompactOutcome::Failed { message: "compacted context could not retain late notices within target budget".into(), kind: CompactFailKind::Size })`.
     - **Target-scoped candidate fitting & strict `B` commit budget:**
       - Fit `fitted` against `spec.target_budget_tokens`, `spec.target_scope`, and `spec.target_accepts_images` (`shrink_assembled_history`, `fit_agents_md_compaction_reminder`, `drop_extra_compaction_reminders`).
       - Measure `candidate_tokens` using `spec.target_scope` and `spec.target_accepts_images`. If `candidate_tokens > spec.target_budget_tokens`, return `Ok(CompactOutcome::Failed { message: format!("compacted context ({candidate_tokens} tokens) exceeds target budget ({} tokens)", spec.target_budget_tokens), kind: CompactFailKind::Size })` **before** calling `capture_rewind_history` or `commit_compact`!
       - Construct `CompactCommitBudget { context_window: spec.target_budget_tokens, estimate }` (strict `B`, **never** `.max(candidate_tokens)`) using `spec.target_scope` and `spec.target_accepts_images`.
   - Export `mod model_switch;` and public types from `crates/shell/src/session/mod.rs`.

- [ ] **Step 4: Run targeted `chat` and `shell` tests to verify pass**

Run (one command at a time):
```bash
cargo test -p chat commit_compact_sets_applied_false_when_rewrite_is_not_committed --message-format short
```
```bash
cargo test -p shell model_switch::tests --message-format short
```
```bash
cargo test -p shell target_compaction_rejects_summaryless_foreign_backend_tool_call_without_placeholder --message-format short
```
Expected: PASS.

- [ ] **Step 5: Commit Task 2**

Run:
```bash
git add crates/chat/src/lib.rs crates/chat/src/actor.rs crates/shell/src/session/model_switch.rs crates/shell/src/session/compact.rs crates/shell/src/session/mod.rs
git commit -m "feat(shell): add target switch budget preflight and target-constrained compaction"
```

---

### Task 3: `SessionActor` Recovery-Before-Switch State Machine & Atomic Commit Gate (`shell`)

**Files:**
- Modify: `crates/shell/src/session/commands.rs`
- Modify: `crates/shell/src/session/handle.rs`
- Modify: `crates/shell/src/session/model_switch.rs`
- Modify: `crates/shell/src/session/actor.rs`
- Modify: `crates/shell/src/session/mod.rs`
- Modify: `crates/shell/src/lib.rs`
- Create: `crates/shell/tests/model_switch_recovery.rs`

**Interfaces:**
- Consumes:
  - `SamplerHandle::discovered_windows()` (Task 1)
  - `ModelSwitchFitStatus`, `ModelSwitchSuccess`, `ModelSwitchError`, `TargetBudgetResolution`, `TargetPreflightDecision`, `compact_chat_for_target`, `verify_final_target_fit` (Task 2)
  - `ChatStateHandle::prepare_route_usage(Option<RouteItem>) -> ChatResult<RouteUsageAdmission>` (`crates/chat/src/handle.rs`)
- Produces:
  - `SessionCommand::SwitchModelWithRecovery { route_name: String, model_id: String, respond_to: oneshot::Sender<Result<ModelSwitchSuccess, ModelSwitchError>> }` in `crates/shell/src/session/commands.rs`
  - `SessionHandle::switch_model_with_recovery(&self, route_name: impl Into<String>, model_id: impl Into<String>) -> Result<ModelSwitchSuccess, ModelSwitchError>` and `SessionHandle::start_switch_model_with_recovery(&self, route_name: impl Into<String>, model_id: impl Into<String>) -> Result<oneshot::Receiver<Result<ModelSwitchSuccess, ModelSwitchError>>, ModelSwitchError>` in `crates/shell/src/session/handle.rs`
  - Re-exports `ModelSwitchFitStatus`, `ModelSwitchSuccess`, `ModelSwitchError` (and `#[cfg(any(test, feature = "test-support"))] pub use session::ModelSwitchTestPause`) from `crates/shell/src/lib.rs`

- [ ] **Step 1: Write failing integration tests in `crates/shell/tests/model_switch_recovery.rs`**

Create `crates/shell/tests/model_switch_recovery.rs` covering the actor-level acceptance matrix (using local `wiremock` servers for old and target endpoints and `shell` test helpers):
1. `direct_fit_switches_without_compaction_request` (Spec #1 & #7): `I == B` and `I < B` commit `RouteItem`, update live route/sampler, emit `SessionEvent::ModelWindows`, return `Ok(DirectFit)`, and make **0** HTTP requests to either model. Same-route/same-model returns `Ok(NoOp)`, while same `model_id` with a shrunken window or changed endpoint runs full preflight (compacting if now over `B`).
2. `switch_skips_preflight_when_target_window_is_unoverridden_default` & `switch_uses_cached_discovered_window_without_network_call` (Spec #2):
   - Target route with `context_window = 256_000, context_window_overridden = false` (never discovered) or `context_window = 0` returns `Ok(SkippedUnknownWindow)` with **0** `/models` or chat HTTP requests even when history is huge; a subsequent oversized turn on that target still triggers existing turn-loop recovery.
   - Route that previously ran `/models` discovery (`discovered_windows` cached in `SessionActor`) uses its cached `W` when switched back to, with **0** new discovery HTTP calls during the switch.
3. `switch_rejects_invalid_target_window_config_before_compaction` (Spec #3): explicit `W = 4_096, O = 4_096` returns `Err(ModelUnchanged { reason })` containing `"invalid target window/max_completion_tokens configuration"`, 0 LLM calls.
4. `switch_rejects_oversized_empty_or_non_compactable_context_before_llm_call` & `switch_rejects_oversized_irreducible_skeleton_before_llm_call` (Spec #2, #4, #5):
   - Startup `[System]` alone exceeding `B` (both when `O` is known and when `O` is omitted) returns `Err(ModelUnchanged)` with 0 LLM calls.
   - Compactable history whose last user message or system/tools/extension context alone exceeds `B` (even when old model's `TokenLedger` last input usage was tiny) returns `Err(ModelUnchanged)` with 0 LLM calls.
5. `switch_compacts_on_current_model_and_commits_smaller_target` & `switch_summarizer_clamps_output_cap_to_active_model_limit` (Spec #3, #8, #10, #20):
   - `200k -> 32k` switch hits **only** the old model's `wiremock` server for summarization (still allowing old-window `Verbatim -> Fitted -> Lossy` input degradation if needed), verifies the HTTP request capped `max_completion_tokens` to the computed summary cap (and when `old_O = 1_024 < target_O = 16_384`, verifies the HTTP request never exceeded `1_024`), rewrites history `<= B`, appends target `RouteItem`, returns `Ok(Compacted)`, and verifies:
     - follow-up turn on target with output `<= R` has `prompt_tokens + completion_tokens <= W`;
     - subsequent turn where target output exceeds `R` or new large prompt exceeds `W` still triggers existing `turn.rs` auto-compact / overflow recovery.
6. `cross_provider_multimodal_to_text_only_switch_uses_filtered_target_view` (Spec #5):
   - History with an image that exceeds `B` if images are counted, but fits `B` when `target.accepts_images = false`, switches via `Ok(DirectFit)` with 0 LLM calls, preserves original persisted image items on disk, omits images on target requests, and emits `SessionEvent::ImagesOmitted`.
7. `cross_provider_convertible_reasoning_and_backend_tool_call_compact_and_switch` & `switch_rejects_unconvertible_reasoning_only_and_summaryless_backend_tool_call_before_compaction` (Spec #6):
   - Foreign `Reasoning` alongside assistant text switches directly (`DirectFit`).
   - Current-scope `Responses` `BackendToolCall { summary: None }` switching to `Messages` runs `Verbatim` compaction on the current `Responses` model, strips `BackendToolCall` from the retained target history, and commits the `Messages` route (`Compacted`).
   - Third-provider encrypted-only sole `Reasoning` (`display_text() == None`, `scope != current_scope`) or third-provider `BackendToolCall { summary: None }` rejects before compaction (`Err(ModelUnchanged)`), with 0 LLM calls and no `[Backend tool call: ...]` placeholder written.
8. `switch_rejects_when_compacted_candidate_still_exceeds_target_budget` & `switch_leaves_history_and_model_unchanged_on_summarizer_failure` (Spec #9 & #10):
   - Oversized summary response, `MaxTokens`-truncated summary, empty/degenerate summary, or HTTP 500 from old model returns `Err(ModelUnchanged)`, makes at most 1 compaction pass (no outer retry loop), and leaves history epoch and route unchanged.
9. `switch_cancel_before_and_after_compaction_commit_preserves_old_route_and_commit_wins_after_claim` (Spec #14 & #17):
   - `SessionCommand::Cancel` while summarizer request is in flight returns `Err(ModelUnchanged { reason: "cancelled" })`, history uncompacted, old route active.
   - `SessionCommand::Cancel` at `ModelSwitchTestPause::AfterCompactBeforeRouteCommit` returns `Err(CompactedModelUnchanged { reason: "cancelled" })`, history compacted (verified on disk reopen), old route active, no target `RouteItem` written.
   - Late `Cancel` after `RouteItem` commit claim does **not** roll back the committed switch (`Ok` still wins).
10. `switch_rolls_back_route_item_when_sampler_rejects_endpoint_after_compaction` & `switch_blocks_sampling_when_compaction_or_route_commit_is_unconfirmed` (Spec #11, #12, #17):
    - Rejected target endpoint after `RouteItem` append writes compensating `previous` `RouteItem`, keeps `sampling_blocked == false`, and returns `Err(CompactedModelUnchanged)`; reopening JSONL from disk restores compacted history on the old route (and confirmed switch reopen restores compacted history on target route).
    - Injected persistence/publication faults during `commit_compact` (post-rename/unconfirmed), `append_route`, `try_update_route_endpoint` (`Unconfirmed`), or route refresh publication set `sampling_blocked == true` (verified by subsequent prompt remaining blocked rather than auto-retrying) and return `Err(UnconfirmedSamplingBlocked)`.
11. `switch_commit_gate_rejects_post_compaction_overflow_notice_and_config_drift_and_preserves_queued_notice` (Spec #10, #15, #16):
    - Using `ModelSwitchTestPause::AfterCompactBeforeRouteCommit`, append a large `BackgroundTaskNotice` via `chat.append_background_task_notice` so total tokens exceed `B`: resuming returns `Err(CompactedModelUnchanged)` with no target `RouteItem` appended and preserves the notice.
    - Using `ModelSwitchTestPause::AfterCompactBeforeRouteCommit`, mutate cached discovered target window / config revision (simulating background `/models` discovery shrinking `W` below compacted size or invalidating `O >= W`) before gate decision: verify the commit gate detects the stale budget and rejects before `RouteItem` commit.
    - Using `ModelSwitchTestPause::InsideCommitGateBeforeDecision` (<200 ms hold while `RouteUsageAdmission` is open), spawn a concurrent `chat.append_background_task_notice`: verify `RouteItem` commits first, the switch returns `Ok(DirectFit)` / `Ok(Compacted)`, and the concurrent `append_background_task_notice` resolves `Ok` immediately afterward with its JSONL entry persisted after `RouteItem` and deduplicated once.
12. `switch_rejects_busy_operations_queues_prompts_without_preemption_and_preserves_set_route` (Spec #13, #16, #18):
    - Active turn / queued prompt / active manual `/compact` rejects `switch_model_with_recovery` with `Err(ModelUnchanged)` without mutating state.
    - During an in-flight switch compaction, `Compact`, `Rewind`, `ReloadResources`, `ReplaceRoutes`, `SetEffort`, `SetEffortAuto`, and a second `SwitchModelWithRecovery` all return busy (`Err`); newly submitted prompts (with text & image attachments) queue behind the switch and automatically dispatch in FIFO order to target on `Ok` (or to old route on known `Err`), while `sampling_blocked == true` keeps queued prompts paused.
    - Dropping/shutting down `SessionHandle` during an in-flight switch cancels the compaction cleanly and releases the sampling permit without leaking.
    - `SessionHandle::set_route` on an oversized context still switches directly without invoking preflight compaction.

- [ ] **Step 2: Run the new integration test target to verify failure**

Run:
```bash
cargo test -p shell --test model_switch_recovery --message-format short
```
Expected: FAIL to compile (`SwitchModelWithRecovery`, `switch_model_with_recovery`, and `ModelSwitchTestPause` not defined yet).

- [ ] **Step 3: Implement `SessionCommand::SwitchModelWithRecovery` and `SessionActor::run_switch_model_with_recovery`**

1. **`crates/shell/src/session/commands.rs` & `crates/shell/src/session/handle.rs`:**
   - Add `SessionCommand::SwitchModelWithRecovery { route_name: String, model_id: String, respond_to: oneshot::Sender<Result<ModelSwitchSuccess, ModelSwitchError>> }`.
   - Add `SessionHandle::start_switch_model_with_recovery` (non-blocking `oneshot::Receiver` for TUI `PendingModelSwitch`) and `SessionHandle::switch_model_with_recovery` (`async` wrapper awaiting `start_switch_model_with_recovery` for tests and direct callers).
2. **Discovered window cache on `SessionActor` (`crates/shell/src/session/actor.rs`):**
   - Add `discovered_route_windows: HashMap<(String, String), (Option<u64>, Option<u32>)>` to `SessionActor`.
   - In `note_runtime_windows` (and at initial startup / before switching away from the current route), query `self.turn_ctx.sampler.discovered_windows()`: when either element is `Some(_)`, merge it into `self.discovered_route_windows.entry((self.turn_ctx.route_name.clone(), self.turn_ctx.provider_scope.model.clone()))`. Clear/refresh entries on `replace_route_catalog` if the route's base URL or backend changed.
3. **`SessionActor` (`crates/shell/src/session/model_switch.rs` + mailbox arms in `crates/shell/src/session/actor.rs`):**
   - Handle `SessionCommand::SwitchModelWithRecovery` in **all** `SessionActor` mailbox `match` blocks:
     - Shutdown drain (`actor.rs` ~5687): reply `Err(ModelSwitchError::ModelUnchanged { reason: "session shut down".into() })`.
     - Rewind nested loop (`actor.rs` ~7940) and manual-compact nested loop (`actor.rs` ~8428): reply `Err(ModelSwitchError::ModelUnchanged { reason: EXTENSION_BUSY.into() })`.
     - Inside `run_switch_model_with_recovery`'s own nested loop: reply `Err(ModelSwitchError::ModelUnchanged { reason: "model switch is already running".into() })` for `SwitchModelWithRecovery`, and reply `Err(EXTENSION_BUSY.into())` for `ReplaceRoutes`, `SetEffort`, `SetEffortAuto`, `Compact`, `Rewind`, `ReloadResources`, `Reload`, `Reconnect`, `SkillsReload`, `SetSkillEnabled`, and `SetModel` (so catalog/effort mutations never run mid-switch).
     - Main idle command loop (`actor.rs` ~9071): call `if self.run_switch_model_with_recovery(route_name, model_id, respond_to).await { break; }`.
   - Execution flow inside `run_switch_model_with_recovery`:
     1. **Preconditions & Snapshot Binding:**
        - Disabled provider -> `Err(ModelUnchanged { reason: "provider is disabled".into() })`.
        - `self.route_switch_busy() || self.nested_operation_active` -> `Err(ModelUnchanged { reason: EXTENSION_BUSY.into() })`.
        - Lookup `target = (route_name, model_id)` in `self.turn_ctx.routes` -> missing returns `Err(ModelUnchanged { reason: "unknown model".into() })`.
        - Same route + model + `!self.turn_ctx.sampling_blocked` + `sampler.current_endpoint() == target.endpoint` -> `self.bind_catalog_provider_origin();` reply `Ok(ModelSwitchSuccess { route_name, model_id, fit_status: ModelSwitchFitStatus::NoOp })`.
        - Capture binding `(start_config_revision = self.config_revision, start_extension_epoch = self.turn_ctx.extensions.epoch(), start_old_route = self.turn_ctx.route_name.clone(), start_old_scope = self.turn_ctx.provider_scope.clone(), start_target_endpoint = target.endpoint.clone())`.
        - Derive `target_scope` via `sampler::derive_provider_scope(...)` -> failure returns `Err(ModelUnchanged { reason: "model switch failed".into() })`.
     2. **Target budget & preflight evaluation:**
        - Look up cached discovered windows for `(target.route_name, target.model_id)` (plus live `sampler.discovered_windows()` if `same`).
        - Resolve `TargetBudgetResolution`:
          - `InvalidConfig` -> `Err(ModelUnchanged { reason: "invalid target window/max_completion_tokens configuration".into() })`.
          - `UnknownWindow` -> skip compaction (`fit_status = SkippedUnknownWindow`) and jump straight to Step 4 (Atomic Commit Gate).
          - `Known { budget, .. }` -> read current model context items (`chat.model_context_usage_snapshot().await`), build live `environment`, `extension_context`, and `tool_defs` (respecting `inherited_fork_surface`), and run `evaluate_target_switch_preflight`:
            - `Reject { reason }` -> `Err(ModelUnchanged { reason })`.
            - `DirectFit { .. }` -> `fit_status = DirectFit`, jump straight to Step 4 (Atomic Commit Gate).
            - `NeedsCompaction { summary_token_cap, require_verbatim_current_scope, .. }` -> proceed to Step 3.
     3. **Single-pass cancellable target-constrained compaction (when `NeedsCompaction`):**
        - If `self.turn_ctx.sampling_blocked`: reject before compaction with `Err(ModelUnchanged { reason: "sampling is paused due to unconfirmed session state".into() })`.
        - Acquire `sampler.begin_execution()` permit (`Err(_)` -> `Err(ModelUnchanged { reason: "authentication required".into() })`).
        - Run `compact_chat_for_target` inside a `NestedLoopState` `tokio::select!` loop (servicing `Cancel`, `Shutdown`, `Delete`, `task_event_rx`, incoming prompts with `start_if_idle: false`, and rejecting mid-switch config/route mutations with `EXTENSION_BUSY`; `compact_chat_for_target` emits `SessionEvent::OperationStarted { operation: SessionOperation::Compacting }` and `SessionEvent::OperationFinished { operation: SessionOperation::Compacting }`).
        - Map compaction result:
          - `Ok(CompactOutcome::Compacted { .. })` -> `compacted = true`, `fit_status = ModelSwitchFitStatus::Compacted`, clear `compact.clear_sticky()`.
          - `Ok(CompactOutcome::Cancelled)` -> return `Err(ModelUnchanged { reason: "cancelled".into() })` (flushing cancel acks & queued prompts).
          - `Ok(CompactOutcome::NothingToCompact)` -> return `Err(ModelUnchanged { reason: "context exceeds target budget and has no compactable turns".into() })`.
          - `Ok(CompactOutcome::Failed { message, .. })` -> return `Err(ModelUnchanged { reason: message })`.
          - `Ok(CompactOutcome::Unconfirmed { id, message, terminal_undelivered, .. })` -> `self.turn_ctx.sampling_blocked = true;` return `Err(UnconfirmedSamplingBlocked { reason: format_unconfirmed(id, message, terminal_undelivered) })`.
          - `Err(ChatError::SizeExceeded | ChatError::ConcurrentMutation | ChatError::PreconditionRejected | ChatError::ContentBudgetExceeded | ChatError::WriterActive)` -> return `Err(ModelUnchanged { reason: err.to_string() })`.
          - `Err(err)` (`PersistenceFailed`, `ActorClosed`, `Io`, `Json`, etc.) -> `self.turn_ctx.sampling_blocked = true;` return `Err(UnconfirmedSamplingBlocked { reason: err.to_string() })`.
     4. **Atomic Commit Gate & Route Publication:**
        - Helper closure `fail_known(compacted, reason)` returns `ModelSwitchError::CompactedModelUnchanged { reason }` if `compacted` else `ModelSwitchError::ModelUnchanged { reason }`.
        - Honor test hook `ModelSwitchTestPause::AfterCompactBeforeRouteCommit` (if armed) while still servicing `SessionCommand::Cancel`! If cancelled or `respond_to.is_closed()`, return `Err(fail_known(compacted, "cancelled".into()))`.
        - Re-verify bound `(start_config_revision, start_extension_epoch, start_old_route, start_old_scope, start_target_endpoint)` against current state and current `self.turn_ctx.routes`; on drift return `Err(fail_known(compacted, "target configuration changed during model switch".into()))`.
        - Re-read `discovered` windows for `(target.route_name, target.model_id)` (picking up any background discovery that completed mid-switch) and re-run `resolve_target_budget`:
          - `InvalidConfig` -> `Err(fail_known(compacted, "invalid target window/max_completion_tokens configuration".into()))`.
          - If `budget_resolution` is `Known { budget: final_budget, .. }`, refresh `final_extension_context` / `final_tool_defs` and verify against `final_budget` below (if preflight saw `UnknownWindow` and background discovery revealed a finite `final_budget` violated by uncompacted history, abort cleanly at the gate rather than switching with stale assumptions).
        - Reserve `route_outbox = self.turn_ctx.events.reserve_route_outbox()` (`Err(())` -> `Err(fail_known(compacted, "route notification budget exceeded".into()))`).
        - Open the atomic `ChatActor` commit gate **unconditionally** (whether `events.has_processing()` is true or false!) via `let staged = self.turn_ctx.chat.prepare_route_usage(saved).await`:
          - While `staged` is open, `ChatActor` holds `cmd_rx` paused so concurrent background task / subagent notices wait in `cmd_tx` without being dropped and cannot mutate history before `append_route` commits.
          - When `final_budget_resolution` is `Known { budget: final_budget, .. }`, synchronously run `verify_final_target_fit(&staged.context, &environment, &final_extension_context, &final_tool_defs, &target_scope, target.endpoint.accepts_images, final_budget)`:
            - `Err(reason)` -> `drop(staged)` (releasing `ChatActor` with zero `RouteItem` written) and return `Err(fail_known(compacted, reason))`.
            - `Ok(omitted)` -> remember `final_images_omitted = omitted`.
          - If `self.turn_ctx.events.has_processing()`, prepare `refresh = prepare_route_refresh(...)` (on `Err(())`, `drop(staged)` and return `Err(fail_known(compacted, "route notification budget exceeded".into()))`).
          - Honor optional short test hook `ModelSwitchTestPause::InsideCommitGateBeforeDecision` (<200 ms).
          - Call `staged.begin_commit(|| !cancelled && !respond_to.is_closed())`:
            - `Err(ChatError::PreconditionRejected)` -> `Err(fail_known(compacted, "cancelled".into()))`.
            - `Err(err)` -> `Err(fail_known(compacted, format!("route save failed: {err}")))`.
          - Await `self.await_config_route(async { committed.await.map_err(|_| ChatError::ActorClosed)? }).await`:
            - `Err(ChatError::ActorClosed | ChatError::PersistenceFailed(_))` -> `self.route_publication_unconfirmed = true; self.turn_ctx.sampling_blocked = true;` return `Err(UnconfirmedSamplingBlocked { reason: "route save unconfirmed".into() })`.
            - `Err(_)` -> return `Err(fail_known(compacted, "route save failed".into()))`.
        - Call `self.turn_ctx.sampler.try_update_route_endpoint(target.endpoint.clone(), &target.route_name)`:
          - `Err(sampler::EndpointUpdateFailure::Unconfirmed)` -> `self.route_publication_unconfirmed = true; self.turn_ctx.sampling_blocked = true;` return `Err(UnconfirmedSamplingBlocked { reason: "sampler route switch unconfirmed".into() })`.
          - `Err(sampler::EndpointUpdateFailure::Rejected(_))` -> if `append_route`, write compensating `previous` `RouteItem`: if `self.append_config_route(previous).await.is_err()`, set `self.turn_ctx.sampling_blocked = true` and return `Err(UnconfirmedSamplingBlocked { reason: "route rollback unconfirmed".into() })`; otherwise return `Err(fail_known(compacted, "model switch failed".into()))`.
        - Publish live route, thinking, `accepts_images`, `route_name`, `provider_scope`, `sampling_blocked = false`, `sync_aux_live_slot`, `bind_catalog_provider_origin`, `compact.clear_sticky()`, emit `SessionEvent::ImagesOmitted` if `!target.endpoint.accepts_images && final_images_omitted`, and publish `refresh` (or `note_windows_and_usage(true, &mut route_outbox).await` when `refresh.is_none()`), matching `apply_set_route` (`crates/shell/src/session/actor.rs:6838-6869`).
        - Reply `Ok(ModelSwitchSuccess { route_name, model_id, fit_status })`.
     5. **Cleanup & Queue Release:**
        - Commit any pending config, flush idle agent inbox, and **only** call `self.start_released_queue(start_next).await` when `!self.turn_ctx.sampling_blocked` (preventing queued prompts from dispatching into an unconfirmed/blocked session!).

- [ ] **Step 4: Run `shell` integration and unit tests to verify pass**

Run (one command at a time):
```bash
cargo test -p shell --test model_switch_recovery --message-format short
```
```bash
cargo test -p shell route_tests --message-format short
```
Expected: PASS across all integration test scenarios and existing route tests.

- [ ] **Step 5: Commit Task 3**

Run:
```bash
git add crates/shell/src/session/commands.rs crates/shell/src/session/handle.rs crates/shell/src/session/model_switch.rs crates/shell/src/session/actor.rs crates/shell/src/session/mod.rs crates/shell/src/lib.rs crates/shell/tests/model_switch_recovery.rs
git commit -m "feat(shell): add SwitchModelWithRecovery actor flow and atomic route commit gate"
```

---

### Task 4: Root Interactive TUI Progress, Cancellation, Notices, and Unix PTY End-to-End Test (`tandrio`)

**Files:**
- Modify: `crates/tandrio/src/ui/snapshots.rs`
- Modify: `crates/tandrio/src/tui/turn_status.rs`
- Modify: `crates/tandrio/src/session_ui/runtime.rs`
- Modify: `crates/tandrio/src/session_ui/overlay_build.rs`
- Modify: `crates/tandrio/src/session_ui/commands.rs`
- Modify: `crates/tandrio/src/session_ui/input.rs`
- Modify: `crates/tandrio/src/session_ui/session_ops.rs`
- Modify: `crates/tandrio/src/session_ui/event_loop.rs`
- Modify: `crates/tandrio/src/session_ui/mod.rs`
- Modify: `crates/tandrio/src/session_ui_tests.rs`
- Create: `crates/tandrio/tests/model_switch_pty.rs`

**Interfaces:**
- Consumes:
  - `shell::{ModelSwitchError, ModelSwitchFitStatus, ModelSwitchSuccess}` and `SessionHandle::start_switch_model_with_recovery` (Task 3)
  - `SessionEvent::OperationStarted { operation: SessionOperation::Compacting }`, `SessionEvent::OperationFinished { operation: SessionOperation::Compacting }`, `SessionEvent::ModelWindows`, and `SessionEvent::Usage` (`crates/shell/src/session/events.rs`)
- Produces:
  - `#[derive(Clone, Debug, PartialEq, Eq)] pub(crate) enum UiOperation` (dropping `Copy`) with `UiOperation::SwitchingModel { target: String }` in `crates/tandrio/src/ui/snapshots.rs`
  - `PendingModelSwitch` state on `SessionRuntime` in `crates/tandrio/src/session_ui/runtime.rs`:
    ```rust
    pub(crate) struct PendingModelSwitch {
        pub(crate) resolved: crate::config::ResolvedModel,
        pub(crate) same: bool,
        pub(crate) endpoint_changed: bool,
        pub(crate) matched_route: Option<shell::RouteSnapshot>,
        pub(crate) rx: tokio::sync::oneshot::Receiver<
            Result<shell::ModelSwitchSuccess, shell::ModelSwitchError>,
        >,
    }
    ```
  - Interactive TUI progress, cancellation, picker lifecycle, and end-to-end PTY verification in `crates/tandrio/tests/model_switch_pty.rs`

- [ ] **Step 1: Write failing TUI unit/runtime tests and Unix PTY integration test**

1. In `crates/tandrio/src/tui/turn_status.rs` (`#[cfg(test)] mod tests`), add `turn_status_prefers_compacting_over_switching_model_and_restores_preparing_after`:
   - Set `ui_operation = Some(UiOperation::SwitchingModel { target: "gpt-small".into() })`: assert `visible_line` renders `"Preparing context for gpt-small…"` and includes the stop/cancel hint (`show_stop: true`).
   - Send `SessionEvent::OperationStarted { operation: SessionOperation::Compacting }`: assert `visible_line` renders `"Compacting…"` (instead of being masked by `ui_operation`).
   - Send `SessionEvent::OperationFinished { operation: SessionOperation::Compacting }` while `ui_operation` is still `SwitchingModel`: assert `visible_line` returns to `"Preparing context for gpt-small…"`.
   - Clear `ui_operation = None`: assert `visible_line` clears (`None`).
2. In `crates/tandrio/src/session_ui_tests.rs`, update existing exhaustive `match cmd` arms for `SessionCommand::SwitchModelWithRecovery` and add runtime tests:
   - `picker_closes_only_after_confirmed_switch_and_stays_open_on_error`:
     - Open `OverlayKind::Model`, submit a model switch whose compaction is paused on a slow mock response: assert `OverlayKind::Model` remains open and `rt.status.model` / footer stay on the old model while `pending_model_switch.is_some()`.
     - On `Ok(Compacted)` / `Ok(DirectFit)` / `Ok(NoOp)`, assert `OverlayKind::Model` closes and `rt.status` / footer update to the target model (with zero warning on `NoOp`/`DirectFit`/`Compacted`).
     - Repeat with failing switches (`Err(ModelUnchanged)`, `Err(CompactedModelUnchanged)`, `Err(UnconfirmedSamplingBlocked)`): assert `OverlayKind::Model` stays open so the user can pick another model, footer stays on the old model, and `model_notice` emits the exact message (`Model unchanged: ...`, `Context compacted; model unchanged: ...`, or `Model switch state unconfirmed; sampling paused: ...`).
   - `ctrl_c_cancels_pending_switch_and_prompts_queue_while_switching`:
     - While `pending_model_switch` is in flight, submit a user prompt `"follow up"` -> verify it queues via `SessionCommand::Prompt` without premature turn start; then inject `InputEvent::CtrlC` -> assert `SessionCommand::Cancel` is sent to `rt.handle`, the in-flight switch aborts, `pending_model_switch` clears, active model remains unchanged, queued prompt restores into composer, and `Model unchanged: cancelled` is surfaced.
   - `duplicate_model_switch_is_rejected_while_pending` & `unknown_window_switch_skips_preparing_progress_and_emits_warning`:
     - Submitting a second `/model <other>` or bare `/model` while `pending_model_switch.is_some()` immediately emits `Model switch already in progress` via `model_notice` without replacing `pending_model_switch`.
     - Switching to a model whose `RouteSnapshot` has `!endpoint.context_window_overridden` (unknown local window) does **not** set `UiOperation::SwitchingModel` (`Preparing context for <target>…` never flashes) and, upon completion (`Ok(SkippedUnknownWindow)`), emits `Target context window unknown; fit check skipped (next-turn overflow recovery remains active)`.
   - `subagent_view_still_rejects_slash_model_command`:
     - Verify `/model <id>` submitted while viewing a subagent transcript is still rejected by `is_subagent_allowed_command` without invoking `start_switch_model_with_recovery`.
3. Create `crates/tandrio/tests/model_switch_pty.rs` (`#![cfg(unix)]`, Spec #19):
   - Allocate a real pseudo-terminal pair with `libc::openpty` (`winsize { ws_row: 30, ws_col: 120, .. }`), spawn `env!("CARGO_BIN_EXE_tandrio")` attached to the slave fd (`setsid` + `TIOCSCTTY`) with an isolated `HOME` containing `.tandrio/config.toml` pointing two models (`big-model` with `context_window = 64000, max_completion_tokens = 4096` and `small-model` with `context_window = 4000, max_completion_tokens = 256`) at a local `wiremock::MockServer`.
   - Feed terminal output bytes from the master fd through a `vte::Parser` screen buffer helper so screen text and footer lines can be asserted deterministically without raw-ANSI flakiness.
   - Run 2 user turns on `big-model` producing enough conversation tokens to exceed `small-model`'s budget (`B = 3,744`) while leaving the irreducible skeleton cleanly under `B`.
   - Send `/model small-model\r` (with a 250 ms delay on `big-model`'s compaction response mock so the TUI renders intermediate progress):
     - Assert the PTY screen renders `Preparing context for` or `Compacting` while old `big-model` is still active in the footer, and verify input/`Ctrl+C` remains responsive.
     - Assert `big-model` receives the compaction request, `small-model` becomes active in the footer after completion, and sending `"follow up after switch\r"` hits `small-model` with compacted history (`<= B`) and renders `small-model`'s assistant reply cleanly before `/exit\r` exits 0.
     - Also cover unknown-window direct switch in PTY (`Preparing context` / `Compacting` absent + `Target context window unknown; fit check skipped` shown) and failing switch notices (`Model unchanged`, `Context compacted; model unchanged`, `Model switch state unconfirmed; sampling paused`).

- [ ] **Step 2: Run targeted `tandrio` unit test to verify failure**

Run:
```bash
cargo test -p tandrio turn_status_prefers_compacting_over_switching_model --message-format short
```
Expected: FAIL to compile (`UiOperation::SwitchingModel` does not exist yet).

- [ ] **Step 3: Implement TUI progress, async switch lifecycle, `Ctrl+C` cancellation, and notices**

1. **`crates/tandrio/src/ui/snapshots.rs`, `crates/tandrio/src/tui/turn_status.rs`, & `crates/tandrio/src/session_ui/session_ops.rs`:**
   - Remove `Copy` from `UiOperation` (`#[derive(Clone, Debug, PartialEq, Eq)]`) and add `UiOperation::SwitchingModel { target: String }`.
   - Update `ui_operation_style(kind: &UiOperation)` in `crates/tandrio/src/tui/turn_status.rs` to borrow `&op.kind` and render `UiOperation::SwitchingModel { target }` as `(ACCENT_PRIMARY, format!("Preparing context for {target}…"), true)` (`show_stop = true`).
   - In `TurnStatus::visible_line`, when `self.ui_operation` is `Some(op)` with `UiOperation::SwitchingModel { .. }` **and** `self.shell_operation` is `Some(shell_op)` with `SessionOperation::Compacting`, render `self.shell_operation` (`Compacting…`) instead of `ui_operation`; keep existing precedence unchanged for all other variants.
   - Update `request.operation.clone()` in `crates/tandrio/src/session_ui/session_ops.rs` where `WaitingForOperation` moves `operation` if needed after dropping `Copy`.
2. **`crates/tandrio/src/session_ui/runtime.rs`:**
   - Add `pub(crate) pending_model_switch: Option<PendingModelSwitch>` to `SessionRuntime` (initialized `None`, cleared whenever a session is replaced via `/new` / `/clear` / `/resume` / `/fork`).
3. **`crates/tandrio/src/session_ui/overlay_build.rs` & `crates/tandrio/src/session_ui/commands.rs`:**
   - Reject bare `/model` (`id: None`) as well as `/model <id>` immediately with `model_notice(view, "Model switch already in progress")` whenever `self.pending_model_switch.is_some()` (never opening/reloading catalog routes or replacing the pending receiver).
   - Split `apply_model_id` into:
     - `start_model_switch(...) -> Option<PendingModelSwitch>`: resolves `resolve_model_token(catalog, id)`, rejects busy sessions (`session_busy` including `pending_model_switch`, `skills_rx`, `reload_rx`), calls `handle.start_switch_model_with_recovery(resolved.route_name.clone(), resolved.model.id.clone())`, and **only** sets `view.set_ui_operation(Some(UiOperation::SwitchingModel { target: display_model_label(catalog, &resolved.route_name, &resolved.model.id) }))` when `matched.is_some_and(|route| route.endpoint.context_window_overridden && route.endpoint.context_window > 0)` (skipping `SwitchingModel` when the target window is unknown locally). Never mutates `status`, footer, or `OverlayKind::Model` before completion.
     - `finish_model_switch(...)`: handles `Result<shell::ModelSwitchSuccess, shell::ModelSwitchError>` on completion:
       - `Ok(success)`: updates `status` with `remember_resolved_model` / `refresh_status_windows` / `rt.sync_status_from_live()` / `rt.status.effort_auto = rt.handle.effort_auto()`, resets `images_omitted_noted = false`, calls `publish_model_footer(view, status, catalog)`, `view.set_context_window(status.context_window)`, closes `OverlayKind::Model` via `let _ = view.overlay(OverlayCommand::Close(OverlayKind::Model))`, emits `view.system(&format!("model {}", status.model), SystemKind::Info)` when `(!same || label_changed) && !view.hosts_overlays()`, and for `ModelSwitchFitStatus::SkippedUnknownWindow` emits `model_notice(view, "Target context window unknown; fit check skipped (next-turn overflow recovery remains active)")`.
       - `Err(ModelSwitchError::ModelUnchanged { reason })`: keeps `OverlayKind::Model` open, calls `model_notice(view, &format!("Model unchanged: {reason}"))`.
       - `Err(ModelSwitchError::CompactedModelUnchanged { reason })`: keeps `OverlayKind::Model` open, calls `model_notice(view, &format!("Context compacted; model unchanged: {reason}"))`.
       - `Err(ModelSwitchError::UnconfirmedSamplingBlocked { reason })`: keeps `OverlayKind::Model` open, calls `model_notice(view, &format!("Model switch state unconfirmed; sampling paused: {reason}"))`.
   - Keep async `apply_model_id` / `handle_model_command` as thin compatibility wrappers calling `start_model_switch` + awaiting its receiver into `finish_model_switch` for existing unit tests in `crates/tandrio/src/session_ui/mod.rs` (updating the mock actors in `mod.rs` & `session_ui_tests.rs` to answer `SwitchModelWithRecovery`).
   - Update `ParsedInput::Prompt`, `send_image_prompt`, `try_invoke_skill`, and `SlashCommand::Effort` in `crates/tandrio/src/session_ui/commands.rs` to treat `self.pending_model_switch.is_some()` as busy (so prompts submitted mid-switch queue in `SessionActor` cleanly without premature turn start).
4. **`crates/tandrio/src/session_ui/session_ops.rs` & `crates/tandrio/src/session_ui/input.rs`:**
   - Pass/include `self.pending_model_switch.is_some()` in `session_busy`, `cancellable_busy`, `ctrl_c_work_outstanding`, `maybe_clear_idle_cancelling`, and `subagent_submit_blocked_reason`.
   - In `InputEvent::CtrlC` (`crates/tandrio/src/session_ui/input.rs`): include `self.pending_model_switch.is_some()` in `root_outstanding` alongside `self.compact_rx.is_some()` (discharging `SessionCommand::Cancel { drop_queue: true, quiet_drop: false, .. }` and `view.set_cancelling()` while preserving queued prompt restoration to the composer draft).
5. **`crates/tandrio/src/session_ui/event_loop.rs`:**
   - Add a `tokio::select!` branch guarded by `if rt.pending_model_switch.is_some()`:
     ```rust
     switch_res = async {
         match rt.pending_model_switch.as_mut() {
             Some(pending) => Some((&mut pending.rx).await),
             None => None,
         }
     }, if rt.pending_model_switch.is_some() => {
         if let Some(pending) = rt.pending_model_switch.take() {
             view.set_ui_operation(None);
             match switch_res {
                 Some(Ok(result)) => {
                     finish_model_switch(rt, pending, result, view);
                 }
                 Some(Err(_)) | None => {
                     model_notice(view, "Model unchanged: session closed");
                 }
             }
             maybe_clear_idle_cancelling(&rt, view);
         }
     }
     ```

- [ ] **Step 4: Run targeted `tandrio` unit tests, PTY integration test, and clippy check**

Run (one command at a time):
```bash
cargo test -p tandrio turn_status_prefers_compacting_over_switching_model --message-format short
```
```bash
cargo test -p tandrio picker_closes_only_after_confirmed_switch --message-format short
```
```bash
cargo test -p tandrio ctrl_c_cancels_pending_switch_and_prompts_queue_while_switching --message-format short
```
```bash
cargo test -p tandrio duplicate_model_switch_is_rejected_while_pending --message-format short
```
```bash
cargo test -p tandrio unknown_window_switch_skips_preparing_progress_and_emits_warning --message-format short
```
```bash
cargo test -p tandrio subagent_view_still_rejects_slash_model_command --message-format short
```
```bash
cargo test -p tandrio --test model_switch_pty --message-format short
```
```bash
cargo clippy -p protocol -p sampler -p chat -p shell -p tandrio --tests --no-deps --message-format short
```
Expected: All unit tests, `model_switch_pty` end-to-end PTY test, and `cargo clippy` PASS with 0 warnings.

- [ ] **Step 5: Commit Task 4**

Run:
```bash
git add crates/tandrio/src/ui/snapshots.rs crates/tandrio/src/tui/turn_status.rs crates/tandrio/src/session_ui/runtime.rs crates/tandrio/src/session_ui/overlay_build.rs crates/tandrio/src/session_ui/commands.rs crates/tandrio/src/session_ui/input.rs crates/tandrio/src/session_ui/session_ops.rs crates/tandrio/src/session_ui/event_loop.rs crates/tandrio/src/session_ui/mod.rs crates/tandrio/src/session_ui_tests.rs crates/tandrio/tests/model_switch_pty.rs
git commit -m "feat(tui): wire interactive model switch recovery progress, cancellation, and PTY tests"
```

---

## Acceptance Criteria Traceability Matrix

Rows `#1`–`#20` below map 1-to-1 to the 20 acceptance items in `docs/superpowers/specs/2026-12-11-model-switch-context-recovery-design.md` (`## 验收`):

| Spec Criterion | Covered In |
| --- | --- |
| #1 `I <= B` (`I < B`, `I == B`, `I == B + 1`) & `R = min(O, floor(W * 15%))` boundary math | Task 2 (`budget_treats_unoverridden_defaults_as_unknown_and_small_window_omitted_max_output_as_valid`), Task 3 (`direct_fit_switches_without_compaction_request`) |
| #2 `W == 0` / unknown `W` skips preflight (0 LLM calls, warning); `O >= W` rejects before compaction; omitted `O` on `W = 32_000` / `32_768` uses 15% floor & checks empty startup skeleton | Task 1, Task 2 (`budget_treats_unoverridden_defaults_as_unknown_and_small_window_omitted_max_output_as_valid`), Task 3 (`switch_skips_preflight_when_target_window_is_unoverridden_default`, `switch_rejects_invalid_target_window_config_before_compaction`, `switch_rejects_oversized_empty_or_non_compactable_context_before_llm_call`), Task 4 (`unknown_window_switch_skips_preparing_progress_and_emits_warning`) |
| #3 `200K -> 32K` recovery on old model, <= `B`, route committed only after confirmed compaction | Task 3 (`switch_compacts_on_current_model_and_commits_smaller_target`), Task 4 (`model_switch_pty.rs`) |
| #4 Skeleton/system/tools/extension cost + old `TokenLedger` low usage independence | Task 2 (`target_reading_view_applies_target_image_filtering_and_excluded_turns`), Task 3 (`switch_rejects_oversized_irreducible_skeleton_before_llm_call`) |
| #5 `accepts_images = false` filtered estimation & requests, persisted images intact, `ImagesOmitted` emitted | Task 2 (`target_reading_view_applies_target_image_filtering_and_excluded_turns`), Task 3 (`cross_provider_multimodal_to_text_only_switch_uses_filtered_target_view`) |
| #6 Cross-provider opaque/reasoning/backend-tool compatibility, no `[Backend tool call: ...]` placeholder | Task 1 (`estimate_request_token_budget_matches_provider_scope_wire_omission`), Task 2 (`target_compaction_rejects_summaryless_foreign_backend_tool_call_without_placeholder`), Task 3 (`cross_provider_convertible_reasoning_and_backend_tool_call_compact_and_switch`, `switch_rejects_unconvertible_reasoning_only_and_summaryless_backend_tool_call_before_compaction`) |
| #7 Same endpoint no-op vs same `model_id` with shrunken window / changed endpoint preflight | Task 3 (`direct_fit_switches_without_compaction_request`) |
| #8 Old-window graded input degradation (`Verbatim -> Fitted -> Lossy`) + clamped active output limit | Task 1 (`spawn_request_clamps_output_budget_to_request_max_output_tokens`), Task 3 (`switch_compacts_on_current_model_and_commits_smaller_target`, `switch_summarizer_clamps_output_cap_to_active_model_limit`) |
| #9 Empty/degenerate/truncated/failed summary or uncompactable tail overflow preserves old history & route | Task 3 (`switch_rejects_oversized_irreducible_skeleton_before_llm_call`, `switch_leaves_history_and_model_unchanged_on_summarizer_failure`) |
| #10 Strict commit budget `B` (never `B.max(candidate_tokens)`), single pass, rejects post-summary overflow | Task 2, Task 3 (`switch_rejects_when_compacted_candidate_still_exceeds_target_budget`, `switch_commit_gate_rejects_post_compaction_overflow_notice_and_config_drift_and_preserves_queued_notice`) |
| #11 Route rejection after confirmed compaction keeps short history, rolls back `RouteItem`, persists across reopen | Task 3 (`switch_rolls_back_route_item_when_sampler_rejects_endpoint_after_compaction`) |
| #12 Unconfirmed compaction, route save, sampler update, or publication sets `sampling_blocked = true` & stops queue | Task 2 (`commit_compact_sets_applied_false_when_rewrite_is_not_committed`), Task 3 (`switch_blocks_sampling_when_compaction_or_route_commit_is_unconfirmed`) |
| #13 Busy rejection before start; post-accept user inputs queue & dispatch to target on `Ok` or healthy old model on known `Err` | Task 3 (`switch_rejects_busy_operations_queues_prompts_without_preemption_and_preserves_set_route`), Task 4 (`ctrl_c_cancels_pending_switch_and_prompts_queue_while_switching`) |
| #14 Cancellation linearization points (during summary / before route claim / after route claim) + no stale cross-session apply | Task 3 (`switch_cancel_before_and_after_compaction_commit_preserves_old_route_and_commit_wins_after_claim`), Task 4 (`ctrl_c_cancels_pending_switch_and_prompts_queue_while_switching`) |
| #15 Final commit gate serializes concurrent background notices & deduplicates delivery without bypass/loss | Task 3 (`switch_commit_gate_rejects_post_compaction_overflow_notice_and_config_drift_and_preserves_queued_notice`) |
| #16 Concurrent `Compact`/`Rewind`/`Reload`/`ReplaceRoutes`/`Switch` rejection, discovery budget drift recheck, clean shutdown/permit release | Task 3 (`switch_commit_gate_rejects_post_compaction_overflow_notice_and_config_drift_and_preserves_queued_notice`, `switch_rejects_busy_operations_queues_prompts_without_preemption_and_preserves_set_route`), Task 4 (`duplicate_model_switch_is_rejected_while_pending`) |
| #17 Disk crash recovery consistency before vs after `RouteItem` save | Task 3 (`switch_cancel_before_and_after_compaction_commit_preserves_old_route_and_commit_wins_after_claim`, `switch_rolls_back_route_item_when_sampler_rejects_endpoint_after_compaction`) |
| #18 Root `/model <id>`, picker, & unhosted input converge; subagent whitelist excludes `/model`; `SessionHandle::set_route` & ACP unchanged | Task 3 (`switch_rejects_busy_operations_queues_prompts_without_preemption_and_preserves_set_route`), Task 4 (`subagent_view_still_rejects_slash_model_command`) |
| #19 End-to-end real Unix PTY interactive test + UI progress/footer/picker/notice states + first target request uses short history | Task 4 (`turn_status_prefers_compacting_over_switching_model_and_restores_preparing_after`, `picker_closes_only_after_confirmed_switch_and_stays_open_on_error`, `crates/tandrio/tests/model_switch_pty.rs`) |
| #20 Post-switch turn stays `<= W` when output `<= R`; output `> R`, oversized follow-up, or unknown-window overflow still triggers normal turn-loop recovery | Task 3 (`switch_compacts_on_current_model_and_commits_smaller_target`, `switch_skips_preflight_when_target_window_is_unoverridden_default`) |
