# MultiAgent V2 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Directly replace Tandrio's V1 flat subagent subsystem with MultiAgent V2 — an addressable arbitrary-depth agent tree rooted at `/root` with persistent attributed agent messaging (`steer`/`queue`/`note`), `fork_turns` context inheritance (`all`/`none` with `TurnAborted` + `fill_missing_tool_results`), role-scoped capability intersection, shared LRU resident capacity (default 4 subagents excluding `/root`), per-session Bash ownership, post-order bounded tree shutdown/delete, V2-only metadata recovery, tree-aware TUI/permission/task views, and headless diagnostics.

## Amendment 2026-12-01 (Revised 2026-12-02) — `fork_turns=all` 提示缓存前缀与执行层工具限制（对齐 Qwen `fork_tools`）

**Decision (Spec §2.1):** `fork_turns=all` inherits the parent sampling request's exact `tools`, final effective system prompt (already including parent `extension_context`: `<available_skills>` and `<deferred_tools>`), and parent `<environment_context>` verbatim, placing the child-specific `SystemReminder(<fork_context>)` (which also carries the immutable execution restrictions so they survive multi-turn compaction) at the **end** of inherited history (right after `TurnAborted` when mid-turn, or after the last inherited item when idle) before the trailing `AgentMessage(Followup)`. This preserves a byte-identical prefix across `tools` + `System` + `User(env)` + inherited dialogue up to the fork cutoff for provider prompt caching (matching Qwen Code's `fork_tools` prefix-sharing goal; unlike Qwen's `{}` redaction, Tandrio keeps `Assistant([c1, c2])` verbatim per Spec §10).

The child executes only within its parent's execution ceiling intersected with the selected role's full tool scope (`allowed_tools` + `disallowed_tools`), unconditionally minus `ask_user`, plus delegation and background-Bash ceilings and `role.max_turns` narrowing. Effective fork mode follows `spawn_agent explicit > role.fork_turns > all` (so `AgentControl::spawn_agent` takes `fork_turns: Option<ForkTurns>`). Under effective `all`, force `PromptMode::Extend` (`custom_system_prompt = None` regardless of `role.prompt_mode`), ignore `role.instructions`, `default_model`, and `default_reasoning_effort`, reject any explicit `model` (including `"inherit"` or blank/whitespace) with `invalid_arguments`, and allow a supported explicit `reasoning_effort` (omitting it maximizes cache hits). Use effective `fork_turns=none` for the full role (`prompt_mode=Full`, `instructions`, model/effort defaults).

Also align role discovery & `output` contract (Spec §2.2, §4):
- Markdown role files primary (`crates/agent/src/roles_md.rs`), `config.toml` `[subagents.roles.<name>]` compatible, 6-layer precedence: `project .tandrio/agents/*.md` > `project .agents/agents/*.md` > `user $TANDRIO_HOME/agents/*.md` (default `~/.tandrio/agents/*.md`) > `user ~/.agents/agents/*.md` > `config.toml` > 3 embedded built-ins (`crates/agent/src/builtin-agents/{default,explorer,reviewer}.md`; built-in `worker` removed as redundant with `default`; `default` omits `fork_turns` -> `all`, while `explorer` and `reviewer` explicitly set `fork_turns: none`). Role names match `[a-z0-9_-]+` (max 64 chars, `root` reserved, supporting hyphenated names like `security-reviewer`, distinct from `task_name`'s `[a-z0-9_]+`). `.md` validation failures (missing `name`/`description`, `name != file_stem`, unknown built-in tool in allowlist while permitting dynamic MCP tool names, invalid `fork_turns`/`thinking-level`/`prompt_mode`/`output`) warn-and-skip without blocking startup; TOML validation failures or built-in collisions fail startup. `Available roles` stays in the system prompt (never inside `spawn_agent`'s tool description schema) to keep `tools` cache-stable, and manual `/reload` (`crates/shell/src/session/reload.rs`) stays synced to the 6-layer discovery while automatic hot-reload is not required.
- Role `output` v1: flat object key-value schema (`string`, `number`, `boolean`, and literal string union enums, all declared keys required); communicate required JSON schema in generated prompt (`none`) or `<fork_context>` (`all`); validate final turn text at completion without yield/re-prompting — invalid JSON/schema records `AgentStatus::Errored` and delivers both format error explanation and raw output text in `TurnResult`.

**Current `main` Delta Alignment:** The 17-task baseline below (plus `feat/auto-approval-and-small-model` merged at `c26de0ba`: `PermissionMode::Auto`, `small_model` / `AuxModelRouter`, `effort_auto`, `auto_title_enabled = false` on children, `UserMessage.user_authored_text` fork backfill in `factory.rs`, `SpawnAgentTool::classifier_projection`, `enrich_spawn_agent_projection`, `AgentControl::role_default_model`, `crates/tools/src/auto_mode.rs`, and `acp/src/extensions.rs` `queue`/`steer` auth checks keeping `version: 1` `advertise_meta` compatible with `agentEvents: {}`) has largely landed on `main` (current symbols: `AgentRecord` and `AGENT_RECORD_VERSION = 1` in `crates/shell/src/subagents/store.rs`, `AGENT_COORDINATION_TOOLS` in `crates/tools/src/subagents.rs`, already-landed `inbox.rs` dual-cursor `mark_delivered_seen_for_messages`, `crates/agent/src/roles_md.rs`, `crates/shell/src/session/reload.rs`, and `crates/acp`). When applying this amendment on `main`, target only the delta behaviors below against the live symbols (migrating `RoleCatalog::builtin()` to the 3 embedded `crates/agent/src/builtin-agents/{default,explorer,reviewer}.md` files while removing built-in `worker` and updating existing `worker` unit tests, aligning `roles_md.rs` for `thinking-level`, `fork_turns`, flat-object `output`, required `name`/`description` + `name == file_stem`, built-in tool checks, and `.md` overriding built-ins, keeping manual `/reload` in `reload.rs` synced to the 6-layer precedence, aligning `SpawnAgentTool::classifier_projection` / `enrich_spawn_agent_projection` via `AgentControl::role_default_fork_turns` so omitted `fork_turns` uses `explicit > role > all`, adding `.agents/agents` / `~/.agents/agents` to Auto-mode protected write paths, and capturing post-`effort_auto` `effective_thinking_level` in `ForkRequestSurface` while preserving `factory.rs` `user_authored_text` backfill and `small_model` forwarding) rather than re-creating landed tasks or changing `AGENT_RECORD_VERSION` gratuitously.

**Implementation boundaries:**
- **Tasks 3–5:** Keep the executable registry separate from the immutable `ForkRequestSurface` (`effective_system_prompt`, ordered `Vec<ToolSpec>`, `inherited_environment_context`, `effective_route`, `effective_thinking_level` captured from the spawning parent request's actual post-`effort_auto` / `stamp_reasoning` level rather than static `ctx.thinking_level`). Capture atomically at/before sampling submission (prior to streaming tool dispatch), keyed by `(turn_id, call_id)` / request generation across multi-step turn loops, with bounded cleanup. For `all`, disable dynamic `extension_context` re-attaching and `reload.rs` `update_system_prompt` overwrites; anchor direct-vs-deferred (`tool_search` / `tool_call`) classification to the inherited declared names rather than child `plan_surface()`; keep `tool_search`/`tool_call` executable whenever an allowed deferred tool is outside inherited `active_specs` and parent allowed the bridge; return a distinct disallowed-tool error (not `unknown tool`) for visible/bridged tools blocked by execution ceiling. Also add `AgentControl::role_default_fork_turns` alongside `role_default_model` so `enrich_spawn_agent_projection` resolves `effective_fork_turns` by `explicit > role > all` and never misclassifies a `fork_turns: none` role as `all` / non-`cross_provider` when `fork_turns` is omitted (stop hardcoding `"all"` for `None` in `SpawnAgentTool::classifier_projection`).
- **Tasks 4, 6, 8, 11, 13:** Embed immutable execution restrictions (executable tools, `ask_user` unavailable, delegation and foreground-only Bash restrictions) in `<fork_context>` (preserved permanently by `compact.rs`), keeping `Followup` to the user task. Reuse parent `User(<environment_context>)` verbatim on create and pass `None` for env override on reload. Preserve `factory.rs` `user_authored_text` backfill from parent `ClientContentStore` and forwarding of `small_model`, `aux_*`, `tandrio_home`, and `protected_skill_roots` across create and cold reload (`ChildPermissionHandle` keeping `auto_approve` live-delegated/read-only; child sessions keeping `auto_title_enabled = false` and `effort_auto = false`), and protect `.agents/agents` + `~/.agents/agents` in `crates/tools/src/auto_mode.rs`, `host.rs`, and `aux_model/approval.rs`. Persist `ForkRequestSurface` in a write-once `0o600` sidecar (`<session_id>.fork_surface.json`, verified `nofollow`) referenced from metadata; missing/corrupt sidecar for `all` yields `ReloadConfigError::MissingForkSurface` (`missing_fork_surface`) and history-only state. MCP/skill refresh updates executable implementations only.
- **Task 9:** Reject `all` + any explicit `model` (including `"inherit"` or blank), unknown `agent_type`, and invalid route/effort before `op_guard` registration, name/capacity reservation, or eviction. Enforce `all` + `model` rejection at both `SpawnAgentTool::run` and `AgentTreeManager::spawn_agent`.
- **Task 17:** Inspect actual adapter requests for byte-identical `tools` + `System` (no double `extension_context`) + `User(env)` + pre-cutoff dialogue prefix and Anthropic `messages.rs` cache-control alignment; verify multi-turn compaction retains `<fork_context>` restrictions; probe denied direct, deferred (`tool_call`), prepared-skill, and background-Bash calls (asserting disallowed-tool error, not `unknown tool`); verify `tool_search`+`tool_call` works for parent-deferred tools under narrow roles and after MCP refresh; verify invalid spawn arguments cannot evict another agent; verify `MissingForkSurface` history-only recovery; and verify ACP `agentEvents` (`version: 1`) `_meta.tandrio` fields only on negotiated connections.

**Architecture:** Preserve the workspace dependency direction: `protocol -> sampler / tools -> {agent, chat} -> shell -> acp -> tandrio` (arrows point to consumers; `tandrio` also consumes `shell` directly, and `agent` and `chat` have no edges between them). Keep the three phases compile-safe:
- **Phase 1 (Tasks 1–4):** Introduces V2 protocol items (`AgentMessage`, `TurnAborted`), `SystemReminder` fork-boundary wire placement, chat schema v4 + `NoticeBook` deduplication + turn-anchor compaction + `spawn_forked`, V2 tool contracts (`AgentPath`, 5 V2 tools, `ToolScope`, `PermissionDecision::AllowSession`, `PermissionPreview` path/session attribution, `TaskRecordSnapshot::owner_agent_path`), and `RoleCatalog` + `AgentCapabilities` dynamic prompts while keeping V1 compiling cleanly.
- **Phase 2 (Tasks 5–12):** Builds the `crates/shell` V2 tree runtime incrementally (`SessionActor` `DeliveryTiming`-aware inbox draining & turn chaining, strict V2 `SubagentBootV2` recovery, `TreeState` identity/inbox/dual-cursor/2-tier LRU eviction, `fork.rs`, core & control `AgentTreeManager`, `JoinSet` post-order tree shutdown/terminate, active-only `has_open_agents()` rewind semantics), then executes a clean V1 cutover in Task 12.
- **Phase 3 (Tasks 13–17):** Wires `[subagents]` config and V2 recovery (Task 13), tree-aware TUI permissions/tasks and transcripts (Tasks 14–15), headless diagnostics (Task 16), and verifies all Spec §9 scenarios, including ACP client coverage in the existing `acp` crate (Task 17).

**Tech Stack:** Rust 2021 workspace (`protocol`, `sampler`, `tools`, `agent`, `chat`, `shell`, `mcp`, `skills`, `tandrio`, `acp`), Tokio (`sync`, `time`, `fs`, `task`), `tokio_util::sync::CancellationToken`, Serde / Schemars, `toml` / `toml_edit`, `uuid` v7, `sha2`, `chrono`, Ratatui / Crossterm.

**Spec:** `docs/superpowers/specs/2026-11-18-multiagent-v2-design.md`

---

## Global Constraints

- **Offline Cargo & target dir:** Run every Cargo command with `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target` and `--offline`. Always run targeted per-crate tests (`cargo test -p <crate> <filter> --offline`) plus `cargo check --workspace --tests --offline` when cross-crate signatures change; do NOT run `cargo test --workspace`. Every single task commit MUST leave `cargo check --workspace --tests --offline` green.
- **Preserve crate DAG:** Keep the dependency direction above. `AgentPath`, `ToolScope`, `AgentStatus`, `SubagentError`, `PermissionDecision`, and `AgentControl` live in `tools`; `RoleCatalog`/`AgentRole`/`AgentCapabilities` live in `agent`; `AgentMessageItem`/`TurnAbortedItem` live in `protocol`.
- **No feature flag, direct V1 replacement (Spec §10):** V2 directly replaces V1; do not retain V1 tools (`spawn_subagent`, `send_subagent_message`, `wait_subagent`, `interrupt_subagent`, `list_subagents`), V1 `SubagentNotice`, or V1 metadata reopening (`version: 1`). V1 raw UUID agent IDs passed as tool `target` return `not_found`.
- **Exact Spec Constants & Rules:**
  - Root canonical path: `"/root"`; `task_name` regex: `^[a-z0-9_]+$` (`"root"` reserved).
  - **No hardcoded depth limit (Spec §2):** Never impose a separate `depth` cap; depth is governed purely by resident slot capacity (`max_resident_subagents`). `AgentPath::depth(&self) -> usize` is informational only (e.g., UI tree indentation).
  - Default max resident subagents: `4` (non-negative integer; `/root` does NOT occupy a slot; `0` keeps only `/root`; tree-wide concurrent running turns cap `1 + max_resident_subagents`, default `5`).
  - `wait_agent` timeouts & wakeups: default `30_000 ms`, min `10_000 ms`, max `3_600_000 ms`; root config override must satisfy `0 < min <= default <= max`; `0 <= timeout_ms < min` clamps to `min` and notes actual value in `message`; `< 0` or `> max` returns `invalid_arguments`; wakes ONLY on caller `NodeActivityLog` activity, `/root` `ParentInputWatch` user interjection, cancel/shutdown, or timeout — **never** on child-session or caller-own background Bash completion (caller-own Bash keeps turn-boundary `BackgroundTaskNotice` / explicit `get_task_output`). Default **1.5s (`1_500 ms`) coalescing window**: when blocking in `wait_agent`, enter the `1_500 ms` coalescing window (capped by remaining `timeout_ms`) ONLY when newly arrived unobserved events consist solely of direct-child turn terminal(s) (`TurnResult`), no `ParentInputWatch` is pending on `/root`, another direct child of the caller is still running (`pending_init`/`running`), and remaining `timeout_ms > 0`; once entered, exiting due to either `1_500 ms` expiry OR the remaining overall `timeout_ms` cap still returns `timed_out: false` with the activity summary and advances the cursor (`timed_out: true` is returned ONLY on zero-activity waits); cut short immediately if all remaining direct children leave `PendingInit | Running` (including init rollback, `terminate_agent`, or crash cleanup, each waking the direct parent's `activity_log.notify()`), or on `/root` user input, incoming non-terminal agent message, or cancel (coalesces **summary only**, never merging bodies — each body is delivered individually once). Photo-finish rule: when user input, agent message, and child terminal arrive nearly simultaneously, report only whichever wins first (**whichever side wins, the losing side remains pending for the next delivery**); always construct the result first -> drop/unsubscribe listeners -> advance `NodeActivityLog` cursor strictly to the reported snapshot (user-input interruption returns `"Wait interrupted by new input."`, `timed_out: false`, leaving cursor untouched).
  - Exact Tool JSON Shapes (Spec §3): `spawn_agent` returns `{"task_name":"/root/build"}`; `send_agent_message` requires `target, message, mode` (no default on `mode`) and returns empty-body ack `{"accepted":true,"message_id":"..."}` (never echoing message body); `interrupt_agent` returns `{"previous_status":"running", ...}`; `list_agents` returns `{"agents":[{"agent_name":"/root/build","agent_status":"completed"}]}`; `wait_agent` returns `{"message":"…","timed_out":false}`.
  - Message & output size caps: input `message` non-blank, preserve newlines, `<= 64 KiB` UTF-8; tool structured JSON output `<= 16 KiB` (`MAX_DISPLAY_BYTES`) valid JSON (`list_agents` overflow returns `result_too_large`, NOT silent truncation); single `TurnResult` body `<= 8 KiB` truncated on UTF-8 char boundary with `truncated: true`.
  - Sampling & Bash budgets: default subagent sampling loop cap `100` per turn (reset per turn; in-turn `steer` does NOT reset; `queue` triggers a new turn with a fresh 100-step budget); per-session Bash caps stay `32` active tasks, `10h` max runtime, `64 MiB`/task, `256 MiB`/session; child sessions default `background_task_auto_wake = false`.
  - Six exact `AgentStatus` values (serde `snake_case`): `pending_init`, `running`, `completed`, `errored`, `interrupted`, `shutdown` (`not_found` is a lookup error, never a status).
  - Filesystem & test hygiene: private dirs `0o700`, files `0o600`, `nofollow` symlink verification on every component below `subagents/`; deterministic barriers / `Notify` / controllable clocks in tests (no long sleeps); always clean spawned child processes in teardown.
- **ACP acceptance (Spec §8 and §9):** Keep the current ACP V1/V2 native projection and compatibility fallback. Gate Tandrio-specific agent attribution separately. Adapt the current `crates/acp` callers during the cutover and extend the existing client suite in Task 17; no external integration branch is required.

---

## Review Focus

High-risk failure modes implied by the spec, each pinned to named tests in its owning task:

1. **Mid-turn fork from a parallel tool batch & prompt-cache prefix (Tasks 1, 2, 5, 8):** If the parent emits `[read_file(c1), spawn_agent(c2)]` together, capture that sampling request's final effective system prompt (post-`attach_extension_context`), ordered tool declarations, `<environment_context>`, and route/effort atomically before streaming dispatch. Keep `[System(inherited_effective_prompt), User(parent_env_verbatim), ...inherited_history..., Assistant([c1, c2]), TurnAborted, SystemReminder(<fork_context>)]`, omitting parent `SessionMeta`/`Route`/`System` duplicates and clearing inherited `User.prompt_index`. Append the initial `Followup` via `append_agent_message` at `high_water + 1`. Copy images with `copy_nofollow`; synthesize `interrupted` tool results before `TurnAborted`. All three adapters preserve byte-identical `tools` + `System` (no double `extension_context`) + `User(env)` + pre-cutoff dialogue prefix (hitting Anthropic `messages.rs` `tools`/`system`/`prev` breakpoints) without emitting a mid-conversation `role: "system"`, and `<fork_context>` keeps immutable execution restrictions intact across multi-turn compaction.
2. **Delivery timing (`steer` vs `queue` vs `note`), lock-free cross-`.await` coordination, RAII guards & stale-generation isolation (Tasks 5, 7, 9, 10, 11):** `NodeInbox` preserves `DeliveryTiming` so in-turn `steer` joins the open turn, `queue` stays buffered until turn end then starts a fresh turn (resetting budget) via atomic `AgentInboxDrainer::on_turn_finished_and_claim_next` under `TreeState` (lossless direct terminal handoff rather than broadcast-only `SessionEvent`), and `note` never wakes idle nodes or resurrects a finishing turn; `SessionPolicy::tighten_with` guarantees live root security tightening applies monotonically across resident children and reloads; `residency_gate` (`Arc<tokio::sync::RwLock<()>>`) pins loaded runtimes during send/reload while eviction uses non-blocking `try_write_owned()` + detached `tokio::spawn` teardown + retry loops; RAII `ResidencySlotGuard`/`PathReservationGuard` (`ReservedPlaceholder` two-phase visibility)/`PendingSpawnGuard`/`ExecutionPermit` + `tokio_util::task::TaskTracker` `TreeAdmissionFence` prevent slot/actor leaks even when futures are dropped mid-await or turns panic; evicting an idle parent while a grandchild posts `TurnResult` and receiving late `TurnEnded` from a stale `runtime_gen` never deadlocks or mutates the active actor.
3. **Zero cross-agent permission grant leakage (`AllowSession`) & targeted approval cancellation (Tasks 3, 5, 14):** Approving once with `y` answers only the originating request. Choosing `a` (`PermissionDecision::AllowSession`) for `/root/build/recovery` inserts the grant ONLY into `/root/build/recovery`'s local `ChildPermissionHandle` (never `/root` or `/root/review`); RAII `waiting_counter` prevents eviction while awaiting approval; interrupting `/root/build/recovery` cancels only asks matching its `source_session_id`.
4. **Dual-cursor `wait_agent` race, photo-finish ordering, 1.5s coalescing window, `ParentInputWatch`, idle `TurnResult` persistence, `note` non-wake & `(caller_session_id, call_id)` retry idempotency (Tasks 7, 9, 10, 15):** `wait_agent` subscribes to `Notify` BEFORE checking `activity_seq > activity_cursor`; when waiting and newly arrived unobserved events consist solely of direct-child `TurnResult`(s) with no pending `/root` `ParentInputWatch`, remaining `timeout_ms > 0`, and other direct children active, opens an up-to-`1_500 ms` coalescing window (bounded by remaining `timeout_ms` — once entered, expiring at either `1_500 ms` or remaining `timeout_ms` still exits with `timed_out: false` and commits cursor; cut short by `/root` input, non-terminal agent message, cancel, or all remaining direct children leaving `PendingInit | Running`, including rollback/terminate/crash notifying parent `activity_log`; merges summary only, never bodies). On exit, follows `peek_unobserved` -> construct summary -> drop/unsubscribe listeners -> `commit_observed_up_to`: whichever wins a photo-finish (user input vs message vs child terminal), the losing side remains pending for the next delivery (`/root` interjection checks `ParentInputWatch` before blocking and returns `"Wait interrupted by new input."` with `timed_out: false` without advancing `NodeActivityLog` cursor; message-vs-terminal order is preserved in inbox and re-readable by cursor); idle resident receivers persist `TurnResult` immediately via `DrainAgentInbox { wake_if_idle: false }` (no-op inside active turns, `poll_rewind`, `run_manual_compact`, or `drive_delete_hook`, never injecting mid-tool-group), and once a subsequent model sampling turn submits those messages via `ctx.sampler.submit_with_token_estimate(...)`, `turn.rs` notifies `AgentInboxDrainer::on_sampling_submitted(&message_ids)` so `NodeActivityLog::mark_delivered_seen_for_messages` (mapping by `message_id` to in-process `NodeInbox` `inbox_seq`, never conflating `ChatActor` `notice_seq`) advances past the already-read contiguous prefix without triggering phantom `wait_agent` wakeups; `note` validates resumability and never marks TUI rows `running`; retries with same `(caller_session_id, call_id)` join in-flight operations and return cached receipts without duplicate creation/enqueue.
5. **Strict V2 reopen validation, active-only rewind taint, distinguishable `NotResumable` & retryable partial cleanup (Tasks 2, 6, 11, 13, 16):** `SubagentBootV2::load` skips `<sid>.jsonl.meta.json` usage sidecars while rejecting V1 agent metadata (`version: 1`), cycles, path mismatches, and symlinks; `has_open_agents()` checks only active/pending work so completed idle residents do not falsely taint unrelated later `/rewind` prompts; partial failure during `JoinSet` post-order `TreeCleanupCoordinator` / `shutdown_descendants` reports every unconfirmed canonical path for retry and forces exit code `1` in headless mode.

---

## File Map

| Layer | Action | File | Responsibility |
| --- | --- | --- | --- |
| Protocol | Modify | `crates/protocol/src/conversation.rs`, `notice.rs`, `messages.rs`, `responses.rs`, `chat_completions.rs`, `notice_encode_tests.rs` | `AgentMessage`, `TurnAborted` variants, wire fragments, tool-group normalization; Task 12 drops V1 `SubagentNotice*` |
| Sampler | Modify | `crates/sampler/src/budget.rs` | Size `AgentMessage` and `TurnAborted` in token budget; Task 12 drops V1 `SubagentNotice` arm |
| Chat | Modify | `crates/chat/src/{lib,commands,handle,actor,usage,compact,persist}.rs`, `subagent_notice_tests.rs`, `tests/persist.rs` | Export `JSONL_SCHEMA_VERSION = 4`, `PersistenceFormat::SchemaV4`, `v4_file_needs_upgrade`, `AppendAgentMessage`, `NoticeBook` key dedup, `last_turn_anchor_index`, `restore_against_items`, `spawn_forked`, `fill_missing_tool_results` before `TurnAborted`; Task 12 drops V1 notice commands |
| Tools | Create | `crates/tools/src/agent_path.rs` | `AgentPath`, `PathError`, single-segment lowercase ASCII validation (`root` reserved), segment-exact prefix matching, non-path ID rejection (no depth limit) |
| Tools | Modify | `crates/tools/src/{subagents,bridge,registry,dispatch,permission,preview,rules,tool,tasks,task_logs,lib}.rs`, `crates/tools/src/implementations/bash.rs`, `tests/subagents.rs` | `AgentStatus` (6 states), `AgentMessageMode`, `ForkTurns`, `WaitBounds`, `AgentControl` (`caller_turn_id`, `caller_call_id`), 5 V2 tools, `ToolScope` intersection/enforcement, `ToolContext::turn_id`, `Tool::parameters_schema`, `SessionPolicy::tighten_with`, `ToolBridge::with_can_background_bash`, `BashTool::with_can_background_bash`, `PermissionDecision::AllowSession`, `PermissionPreview::{source_agent_path, source_session_id}`, `TaskRecordSnapshot::owner_agent_path`, `AgentSnapshotV2`, `TreeCleanupReport`, `NotResumable(String)`, `AgentSendResult`; Task 12 drops V1 `SubagentControl`/tools |
| Agent | Create | `crates/agent/src/roles.rs`, `crates/agent/src/roles_md.rs`, `crates/agent/src/builtin-agents/{default,explorer,reviewer}.md`, `crates/agent/templates/multiagent-v2.md` | `AgentRole` (`fork_turns`, `output`, `prompt_mode`, `max_turns`, `disallowed_tools`), `RoleCatalog`, 3 embedded built-in role `.md`s, 6-layer `.md` parser/discovery (`[a-z0-9_-]+` names) + flat-object `RoleOutputSchema` validator, `ModelOptionInfo`, `AgentCapabilities`, dynamic V2 prompt & Spec §2.1 fork boundary copy |
| Agent | Modify | `crates/agent/Cargo.toml`, `crates/agent/templates/prompt.md`, `crates/agent/src/{config,prompt,builder,lib}.rs`, `tests/prompt.rs` | Add `serde` dependency; capability-split `prompt.md`; wire `AgentCapabilities` into `AgentBuilder`, `render_v2_system_prompt`, `render_fork_boundary_message` |
| Shell | Create | `crates/shell/src/subagents/{boot,control_view,fork,inbox,tree}.rs`, `tests/multiagent_v2_acceptance.rs` | V2 metadata boot/validation (ignoring chat usage sidecars), per-caller `AgentControlView`, fork prefix & `copy_nofollow` images & ancestor `ToolScope`, `DeliveryTiming`-aware inbox & dual-cursor activity (`mark_delivered_seen_for_messages`), tree state & 2-tier LRU eviction, §9 10-scenario matrix |
| Shell | Modify | `crates/shell/src/session/{commands,events,mod,actor,turn,steer,tool_calls,handle,spawn,compact,tasks,rewind_cmd,rewind_state}.rs` | `AgentWake`, `DrainAgentInbox`, atomic `NextAgentTurn` chaining, `SnapshotForFork`, `compact.rs` notice migration, `MutationLockKey::None` for V2 tools, real-user steer priority, `Task*` correlation, `AllowSession` handling, active-only `has_open_agents()` |
| Shell | Modify | `crates/shell/src/subagents/{config,control_slot,factory,manager,manager_tests,mod,permission,store}.rs`, `host.rs`, `lib.rs`, `tests/*` | Local-grant + `waiting_counter` `ChildPermissionHandle`, `PersistedChildConfig` v2 (effective `ToolScope`), `AgentRecordV2`, lock-short `AgentTreeManager`, `TreeCleanupCoordinator` & `JoinSet` post-order `shutdown_descendants`/`shutdown_tree_with_report`, `terminate_agent`, live `/root` tracking, `SessionWiring` bounds & roles |
| Tandrio | Modify | `crates/tandrio/src/{config,lib,subagent_resolve,permission_ui,headless}.rs` | `[subagents]` TOML config & validation, V2 `SourceChildConfigResolver`, `AllowSession` reply, headless tree stderr & exit `1` |
| Tandrio | Modify | `crates/tandrio/src/ui/{session_view,overlay,input_event}.rs`, `session_ui/*`, `tui/*`, `session_ui_tests.rs`, `tests/*` | `PermissionPreview` / `TaskRecordSnapshot` / `SessionCommand` sync, permission path title & `AllowSession`, tree `/tasks` (`(owner_session_id, task_id)`), tree `/agents`, multi-level `subagent_view_stack`, V2 progress rows (`note` non-running), TUI/CLI tests |
| ACP | Modify | `crates/acp/src/{extensions,gateway,subagents}.rs`, affected shell API consumers, `crates/acp/tests/subagents.rs` | Preserve native/compatibility projection, negotiate Tandrio agent attribution separately, verify the V2 tree against existing ACP V1/V2 clients. |

---

## Phase 1: Protocol, Chat Persistence, Tool Contracts, Roles & Prompts

### Task 1: Protocol & Sampler — `AgentMessage` + `TurnAborted` Variants, Fork-Boundary `SystemReminder` Placement & Budget

**Files:**
- Modify: `crates/protocol/src/conversation.rs:21-124,530-795,950-1060`
- Modify: `crates/protocol/src/conversation/notice.rs:75-212`
- Modify: `crates/protocol/src/conversation/messages.rs:43-127,285-295`
- Modify: `crates/protocol/src/conversation/responses.rs:26-146`
- Modify: `crates/protocol/src/conversation/chat_completions.rs:195-272`
- Modify: `crates/protocol/src/conversation/notice_encode_tests.rs`
- Modify: `crates/sampler/src/budget.rs:113-157`
- Modify: `crates/chat/src/usage.rs:156-193` (compile-bridge arm, completed in Task 2)
- Modify: `crates/chat/src/compact.rs:40-57` (compile-bridge arm, completed in Task 2)
- Modify: `crates/tandrio/src/tui/transcript.rs` (compile-bridge arm if needed, completed in Task 15)

**Interfaces:**
- *Consumes:* `ConversationItem`, `normalize_subagent_notices`, `tool_group_end`, `wrap_system_reminder`, `RequestTokenEstimate`, `TokenEstimateBuilder`.
- *Produces:*
  - `protocol::AgentMessageKind::{Message, Followup, TurnResult}` (`#[serde(rename_all = "snake_case")]`)
  - `protocol::AgentTurnStatus::{Completed, Errored, Interrupted}` (`#[serde(rename_all = "snake_case")]`)
  - `protocol::AgentMessageItem { pub notice_seq: u64, pub message_id: String, pub sender_session_id: String, pub sender_path: String, pub recipient_session_id: String, pub recipient_path: String, pub kind: AgentMessageKind, pub turn_id: Option<String>, pub status: Option<AgentTurnStatus>, pub body: String, pub truncated: bool }`
  - `protocol::AgentMessageDraft` (same fields except `notice_seq`)
  - `protocol::AgentMessageReceipt { pub notice_seq: u64 }`
  - `protocol::TurnAbortedItem { pub reason: String }`
  - `protocol::ConversationItem::AgentMessage(AgentMessageItem)` (`#[serde(rename = "agent_message")]`)
  - `protocol::ConversationItem::TurnAborted(TurnAbortedItem)` (`#[serde(rename = "turn_aborted")]`)
  - `protocol::agent_message_fragment(msg: &AgentMessageItem) -> String`
  - `protocol::turn_aborted_fragment(aborted: &TurnAbortedItem) -> String`

**Design note on Fork Boundary Encoding:** Spec §2.1 places the `<fork_context>` reminder at the **end** of inherited history (`[System(inherited_effective_prompt), User(parent_env_verbatim), ...inherited..., (TurnAborted), SystemReminder(<fork_context>), AgentMessage(Followup)]`). Storing `<fork_context>` as `ConversationItem::SystemReminder` preserves a byte-identical prefix before the boundary for provider prompt caching across all 3 adapters (including Anthropic `messages.rs` `tools`/`system`/`prev` cache breakpoints), keeps child-specific metadata and execution restrictions out of top-level `system` / `instructions`, and avoids emitting a non-leading `role: "system"` in Chat Completions.

- [ ] **Step 1: Write failing protocol and sampler budget tests**
  In `crates/protocol/src/conversation/notice_encode_tests.rs`, add `encode_all_three_adapters_handle_agent_message_turn_aborted_and_fork_boundary` (Review Focus #1):
  ```rust
  #[test]
  fn encode_all_three_adapters_handle_agent_message_turn_aborted_and_fork_boundary() {
      let msg = ConversationItem::AgentMessage(AgentMessageItem {
          notice_seq: 7,
          message_id: "msg-1".into(),
          sender_session_id: "sess-build".into(),
          sender_path: "/root/build".into(),
          recipient_session_id: "sess-root".into(),
          recipient_path: "/root".into(),
          kind: AgentMessageKind::TurnResult,
          turn_id: Some("turn-9".into()),
          status: Some(AgentTurnStatus::Completed),
          body: "line1\nline2".into(),
          truncated: false,
      });
      let items = vec![
          ConversationItem::system("inherited sys"),
          ConversationItem::user("<environment_context>cwd=/repo</environment_context>"),
          ConversationItem::assistant("", vec![ToolCall { id: "c1".into(), name: "read_file".into(), arguments: "{}".into() }]),
          msg.clone(),
          ConversationItem::tool_result("c1", "interrupted"),
          ConversationItem::TurnAborted(TurnAbortedItem { reason: "fork_boundary".into() }),
          ConversationItem::system_reminder("FORK_BOUNDARY_MARKER"),
      ];
      let msg_json = serde_json::to_value(&msg).unwrap();
      assert_eq!(msg_json["type"], "agent_message");
      let cc = encode_chat_completions(&ConversationRequest::new(
          ProviderScope::new(ApiBackend::ChatCompletions, "p", "m"),
          items.clone(),
          vec![],
      ))
      .unwrap();
      let msgs_cc = cc["messages"].as_array().unwrap();
      // Only message[0] is role=system; boundary stays after TurnAborted at the end of inherited history.
      assert_eq!(msgs_cc.iter().filter(|m| m["role"] == "system").count(), 1);
      let env_pos = msgs_cc.iter().position(|m| m["content"].as_str().is_some_and(|s| s.contains("<environment_context>"))).unwrap();
      let tool_pos = msgs_cc.iter().position(|m| m["role"] == "tool").unwrap();
      let agent_pos = msgs_cc.iter().position(|m| m["content"].as_str().is_some_and(|s| s.contains("<agent_message"))).unwrap();
      let aborted_pos = msgs_cc.iter().position(|m| m["content"].as_str().is_some_and(|s| s.contains("<turn_aborted"))).unwrap();
      let bound_pos = msgs_cc.iter().position(|m| m["content"].as_str().is_some_and(|s| s.contains("FORK_BOUNDARY_MARKER"))).unwrap();
      assert!(env_pos < tool_pos && tool_pos < agent_pos && agent_pos < aborted_pos && aborted_pos < bound_pos);
      assert!(msgs_cc[agent_pos]["content"].as_str().unwrap().contains("from=\"/root/build\""));
      let fragment = msgs_cc[agent_pos]["content"].as_str().unwrap();
      let (_, payload) = fragment.split_once(">\n").unwrap();
      let encoded = payload.strip_suffix("\n</agent_message>").unwrap();
      assert_eq!(serde_json::from_str::<String>(encoded).unwrap(), "line1\nline2");

      let anth = messages::encode_messages(&ConversationRequest::new(
          ProviderScope::new(ApiBackend::Messages, "p", "m"),
          items.clone(),
          vec![],
      ))
      .unwrap();
      let system = anth["system"].as_array().unwrap();
      assert!(system.iter().any(|b| b["type"] == "text" && b["text"] == "inherited sys"));
      assert!(!system.iter().any(|b| b["text"].as_str().is_some_and(|s| s.contains("FORK_BOUNDARY_MARKER"))));
      let anth_msgs = anth["messages"].as_array().unwrap();
      // Cache-control breakpoints may wrap user text in a text-block array.
      assert!(anth_msgs[0]["content"].to_string().contains("<environment_context>"));
      assert!(anth.to_string().contains("turn_aborted"));
      assert!(anth_msgs.last().unwrap()["content"].to_string().contains("FORK_BOUNDARY_MARKER"));

      let resp = responses::encode_responses(&ConversationRequest::new(
          ProviderScope::new(ApiBackend::Responses, "p", "m"),
          items,
          vec![],
      ))
      .unwrap();
      assert!(!resp["instructions"].as_str().unwrap().contains("FORK_BOUNDARY_MARKER"));
      let resp_in = resp["input"].as_array().unwrap();
      assert!(resp.to_string().contains("turn_aborted"));
      assert!(resp_in.last().unwrap().to_string().contains("FORK_BOUNDARY_MARKER"));
  }
  ```
  Also add `agent_message_budget_counts_fragment` in `crates/sampler/src/budget.rs` tests verifying `estimate_request_token_budget` counts both `AgentMessage` and `TurnAborted` fragments into `RequestTokenEstimate`.

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol encode_all_three_adapters_handle_agent_message --offline`
  Expected: FAIL with unresolved type `AgentMessageItem` / variant `AgentMessage`.

- [ ] **Step 3: Implement `AgentMessage` + `TurnAborted` across `protocol`, `sampler`, and compile-bridge arms**
  - In `crates/protocol/src/conversation.rs`: define `AgentMessageKind`, `AgentTurnStatus`, `AgentMessageItem`, `AgentMessageDraft`, `AgentMessageReceipt`, `TurnAbortedItem`; add `AgentMessage` and `TurnAborted` to `ConversationItem`; update `notice_seq()` (`Self::AgentMessage(m) => Some(m.notice_seq)`) and `is_notice()`; re-export `agent_message_fragment`, `turn_aborted_fragment` from `crates/protocol/src/conversation.rs` (picked up by `pub use conversation::*;` in `crates/protocol/src/lib.rs`).
  - In `conversation/notice.rs`, encode trusted routing attributes and an unambiguous body. Emit `<agent_message ...>\n{encoded_body}\n</agent_message>`. Use XML-escaped attributes and a JSON string literal for the body, escaping literal angle brackets and ampersands as JSON Unicode escapes. This also supports control characters. Keep the raw body in JSONL and count the emitted fragment in the request budget. Decode the body in tests and compare the exact original text, including newlines, XML delimiters, quotes, NUL and multibyte characters.
  - Keep a delivered `AgentMessage` ahead of any subsequent assistant response it informed. Leave it out of the blanket prefix-token sweep. Delay only messages encountered inside an already open assistant/tool group until all its results are present. Preserve their relative order and the existing reasoning/legacy-notice pairing behavior. Across all three adapters, assert both `Followup → Assistant(call) → ToolResult` and `Assistant(call) → AgentMessage → ToolResult` wire order, including a following tool group. Encode `TurnAborted` at the repaired boundary.
  - In `crates/protocol/src/conversation/{messages,responses,chat_completions}.rs`: encode `AgentMessage` as a `user` role message with `agent_message_fragment` (flushing pending assistant/tool batches and resetting `can_replay_tool_item_ids = false` in `responses.rs`), and `TurnAborted` as a `user` role message with `turn_aborted_fragment`; add `TurnAborted` and `AgentMessage` to `encodes_chat_message`.
  - In `crates/sampler/src/budget.rs`: size `AgentMessage` by `&protocol::agent_message_fragment(m)` and `TurnAborted` by `&protocol::turn_aborted_fragment(a)` inside `TokenEstimateBuilder::add_item`.
  - Add temporary compile-bridge match arms in `crates/chat/src/{usage,compact}.rs` (completed in Task 2).

- [ ] **Step 4: Run tests and workspace compile check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol notice_encode --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler budget --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS across `protocol`, `sampler`, and full `--workspace --tests` compile check.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/protocol crates/sampler/src/budget.rs crates/chat/src/usage.rs crates/chat/src/compact.rs
  git commit -m "feat(protocol): add AgentMessage and TurnAborted items with three-adapter encoding"
  ```

---

### Task 2: Chat — `NoticeBook` Deduplication, Turn-Anchor Compaction, Usage Restore, Schema v4 Upgrade & `spawn_forked`

**Files:**
- Modify: `crates/chat/src/lib.rs:18-47`
- Modify: `crates/chat/src/commands.rs:105-130`
- Modify: `crates/chat/src/handle.rs:98-405`
- Modify: `crates/chat/src/actor.rs:250-300,639-860,1296-1505`
- Modify: `crates/chat/src/usage.rs:83-292`
- Modify: `crates/chat/src/compact.rs:33-112,340-465`
- Modify: `crates/chat/src/persist.rs:11-55,457-537`
- Modify: `crates/chat/src/subagent_notice_tests.rs`
- Modify: `crates/chat/tests/persist.rs`

**Interfaces:**
- *Consumes:* `protocol::{AgentMessageItem, AgentMessageDraft, AgentMessageReceipt, AgentMessageKind, TurnAbortedItem, ConversationItem}`.
- *Produces:*
  - `pub const chat::JSONL_SCHEMA_VERSION: u32 = 4;` (re-exported from `crates/chat/src/lib.rs`)
  - `ChatCommand::AppendAgentMessage { message: AgentMessageDraft, reply: oneshot::Sender<ChatResult<AgentMessageReceipt>> }`
  - `ChatStateHandle::append_agent_message(&self, message: AgentMessageDraft) -> ChatResult<AgentMessageReceipt>`
  - `ChatStateHandle::spawn_forked(path: PathBuf, items: Vec<ConversationItem>) -> ChatResult<Self>`
  - `chat::is_fork_boundary_reminder(item: &ConversationItem) -> bool` (re-exported from `crates/chat/src/lib.rs`, matching `ConversationItem::SystemReminder(r)` where `r.content.starts_with("<fork_context")`)
  - `chat::last_turn_anchor_index(items: &[ConversationItem]) -> Option<usize>` (re-exported from `crates/chat/src/lib.rs`; searches strictly **after** `max(rposition(is_fork_boundary_reminder), rposition(is_fork_boundary_turn_aborted))` for the last non-environment, non-interjection `User` OR `AgentMessage` with `kind == AgentMessageKind::Followup`, while keeping `last_user_index` semantics intact for existing rewind callers/tests)
  - `chat::usage::agent_message_key(message_id: &str) -> String`
  - `chat::usage::agent_turn_result_key(sender_session_id: &str, turn_id: &str) -> String`

- [ ] **Step 1: Write failing chat tests for fork prefix preservation, dedup, usage restore & turn-anchor compaction**
  In `crates/chat/tests/persist.rs`, add `spawn_forked_preserves_unclosed_tools_until_first_build_request_fills_interrupted_before_turn_aborted` (Review Focus #1):
  ```rust
  #[tokio::test]
  async fn spawn_forked_preserves_unclosed_tools_until_first_build_request_fills_interrupted_before_turn_aborted() {
      let dir = tempfile::tempdir().unwrap();
      let path = dir.path().join("child.jsonl");
      // Inherited prefix already contains notice_seq = 5 (e.g. an earlier parent AgentMessage);
      // spawn_forked does NOT hardcode notice_seq = 1 for the child's initial task.
      let forked = vec![
          ConversationItem::system("inherited sys"),
          ConversationItem::user("<environment_context>...</environment_context>"),
          ConversationItem::user("parent prompt"),
          ConversationItem::AgentMessage(AgentMessageItem {
              notice_seq: 5,
              message_id: "prior-parent-msg".into(),
              sender_session_id: "sess-peer".into(),
              sender_path: "/root/peer".into(),
              recipient_session_id: "sess-root".into(),
              recipient_path: "/root".into(),
              kind: AgentMessageKind::Message,
              turn_id: None,
              status: None,
              body: "inherited msg".into(),
              truncated: false,
          }),
          ConversationItem::assistant("", vec![
              ToolCall { id: "c_read".into(), name: "read_file".into(), arguments: "{}".into() },
              ToolCall { id: "c_spawn".into(), name: "spawn_agent".into(), arguments: "{}".into() },
          ]),
          ConversationItem::TurnAborted(TurnAbortedItem { reason: "fork_boundary".into() }),
          ConversationItem::system_reminder("<fork_context>FORK_BOUNDARY</fork_context>"),
      ];
      let handle = ChatStateHandle::spawn_forked(path.clone(), forked).await.unwrap();
      // Initial task is appended post-spawn via ChatActor, continuing strictly at high_water + 1 (seq = 6).
      let receipt = handle
          .append_agent_message(AgentMessageDraft {
              message_id: "init-1".into(),
              sender_session_id: "sess-root".into(),
              sender_path: "/root".into(),
              recipient_session_id: "sess-child".into(),
              recipient_path: "/root/build".into(),
              kind: AgentMessageKind::Followup,
              turn_id: None,
              status: None,
              body: "child initial task".into(),
              truncated: false,
          })
          .await
          .unwrap();
      assert_eq!(receipt.notice_seq, 6);
      // Raw JSONL retains unclosed calls without creating User prompt_index or parent rewind points.
      assert!(!chat::rewind::rewind_points_path(&path).exists());
      let raw = handle.items().await.unwrap();
      assert_eq!(raw.iter().filter(|i| matches!(i, ConversationItem::ToolResult(_))).count(), 0);
      assert!(raw.iter().filter_map(|i| match i { ConversationItem::User(u) => u.prompt_index, _ => None }).collect::<Vec<_>>().is_empty());
      // First build_request synthesizes "interrupted" results immediately before TurnAborted.
      let req = handle.build_request(vec![], ProviderScope::new(ApiBackend::ChatCompletions, "p", "m")).await.unwrap();
      let tr_positions: Vec<usize> = req.request.items.iter().enumerate()
          .filter_map(|(idx, i)| matches!(i, ConversationItem::ToolResult(r) if r.content == "interrupted").then_some(idx))
          .collect();
      let aborted_pos = req.request.items.iter().position(|i| matches!(i, ConversationItem::TurnAborted(_))).unwrap();
      assert_eq!(tr_positions.len(), 2);
      assert!(tr_positions.into_iter().all(|p| p < aborted_pos));
  }
  ```
  Also in `crates/chat/src/subagent_notice_tests.rs`, add:
  - `append_agent_message_dedups_by_message_id_and_turn_result_and_upgrades_v2_v3_header_and_restores_ledger`: verifies `NoticeBook` idempotency for `Message` (`message_id`) and `TurnResult` (`(sender_session_id, turn_id)`), verifies appending `AgentMessage` to a Schema v2/v3 file rewrites header to `{"schema_version":4}` atomically, and verifies `TokenLedger::restore_against_items` counts `AgentMessage` with `notice_seq > authoritative_notice_seq`.
  - `child_compaction_anchors_on_followup_agent_message_for_fork_none_and_fork_all`: verifies `last_turn_anchor_index` searches after `max(rposition(is_fork_boundary_reminder), rposition(is_fork_boundary_turn_aborted))` so it finds `AgentMessage(Followup)` in a `fork_turns="none"` history (zero `User` items), skips stale inherited pre-fork `User`/`Followup` items in `fork_turns="all"`, AND verifies `prepare_compact_history`, `assemble_compacted_history_with`, `overlay_live_envelope`, `drop_extra_compaction_reminders`, and `shrink_assembled_history` preserve `[System, User(env), SessionMeta*, SystemReminder(<fork_context...>)]` (keeping immutable `<fork_context>` execution restrictions intact once inherited history is compacted) without dropping or duplicating boundary reminders across repeated child compactions and rewinds!

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p chat spawn_forked_preserves --offline`
  Expected: FAIL with missing `spawn_forked` method on `ChatStateHandle`.

- [ ] **Step 3: Implement schema v4, `fill_missing_tool_results` boundary, `NoticeBook` keys, usage restore, turn-anchor compaction & `spawn_forked`**
  - In `crates/chat/src/persist.rs` & `lib.rs`: bump `pub const JSONL_SCHEMA_VERSION: u32 = 4;` and export it from `crates/chat/src/lib.rs`; add `PersistenceFormat::SchemaV4` and update `PersistenceFormat::from_schema_version` (`<=1 -> LegacyV1`, `2 -> SchemaV2`, `3 -> SchemaV3`, `>=4 -> SchemaV4`); update `jsonl_header_for_items` to return `4` when items contain `AgentMessage` or `TurnAborted`, `3` when `Route`, else `2`; in `fill_missing_tool_results`, skip `AgentMessage` (alongside `SubagentNotice`/`BackgroundTaskNotice`) inside a tool group and break at `TurnAborted(_)` so synthesized `"interrupted"` `ToolResult`s splice immediately before `TurnAborted`.
  - In `crates/chat/src/usage.rs`: add `agent_message_key(message_id)` (`"agent_msg\0{message_id}"`) and `agent_turn_result_key(sender_session_id, turn_id)` (`"agent_turn\u{1f}{sender_session_id}\u{1f}{turn_id}"`); update `estimate_items_tokens` for `AgentMessage` & `TurnAborted`; update `reconcile_notice_book` AND **both** loops in `TokenLedger::restore_against_items` (`crates/chat/src/usage.rs:97-117`) — extract `ConversationItem::AgentMessage(m) => m.notice_seq` in the notice-seq accumulation loop (lines 99–103) AND add `ConversationItem::AgentMessage(_)` to the exclusion `continue` guard in the `tail` loop (lines 109–112) so post-anchor `AgentMessage` items are never double-counted.
  - In `crates/chat/src/compact.rs`: add `pub fn is_fork_boundary_reminder(item: &ConversationItem) -> bool` (matching `ConversationItem::SystemReminder(r)` where `r.content.starts_with("<fork_context")`) and `pub fn last_turn_anchor_index(items: &[ConversationItem]) -> Option<usize>` (starting immediately after `max(items.iter().rposition(is_fork_boundary_reminder), items.iter().rposition(is_fork_boundary_turn_aborted))` when present, and matching the last non-environment, non-interjection `User` OR `AgentMessage(m)` with `m.kind == AgentMessageKind::Followup`); switch `is_compactable`, `select_working_tail_from_items`, `assemble_compacted_history_with`, `fit_skeleton_working_tail`, and `drop_working_tail` to `last_turn_anchor_index`; include `AgentMessage` & `TurnAborted` in `is_compactable` (both compactable prior to anchor; `TurnAborted` always compactable) and `is_keepable_tail_item` (keep `AgentMessage` & `TurnAborted`); keep `is_fork_boundary_reminder` inside `prepare_compact_history` (so the summarizer understands parent-child handoff); in `assemble_compacted_history_with`, once pre-anchor history is summarized, preserve any `is_fork_boundary_reminder` item from `items` immediately after `System` (and any `User(env)` / `SessionMeta*` if present) and before the `last_turn_anchor_index` item so multi-turn compactions never drop `<fork_context>` execution restrictions; in `overlay_live_envelope`, deduplicate `is_fork_boundary_reminder` items from `history` and re-insert the single `is_fork_boundary_reminder` from `live` (if present) immediately after `[System, User(env), SessionMeta*]` so neither compaction nor `/rewind` ever drops or duplicates `<fork_context...>`; in `drop_extra_compaction_reminders`, explicitly exempt `is_fork_boundary_reminder(item)` alongside `CONTINUATION_PREFIX`; and ensure `shrink_assembled_history` preserves `[System, User(env), SessionMeta*, SystemReminder(<fork_context...>)]` (`prefix = items[..=anchor_idx]`). Re-export `is_fork_boundary_reminder` and `last_turn_anchor_index` from `crates/chat/src/lib.rs`.
  - In `crates/chat/src/actor.rs`: include `AgentMessage` in `max_notice_seq`, `uncovered_notice_tokens`, `anchor_matches`, `live_matches_snapshot`, and `merge_compact_candidate`; add `v4_file_needs_upgrade(persistence)` so appending `AgentMessage` or `push(TurnAborted)` on `LegacyV1 | SchemaV2 | SchemaV3` atomically rewrites the header to v4; implement `ChatCommand::AppendAgentMessage` (using `agent_turn_result_key` for `TurnResult` with `turn_id` and `agent_message_key` otherwise, assigning `notice_seq`, pushing item, and persisting meta).
  - In `crates/chat/src/commands.rs` & `handle.rs`: add `ChatCommand::AppendAgentMessage`, `ChatStateHandle::append_agent_message`, and `ChatStateHandle::spawn_forked(path, items)` (atomically writes JSONL via `persist::write_jsonl_file_atomic`, opens append handle, seeds `NoticeBook` via `reconcile_notice_book` with empty meta, `next_prompt_index = 1`, `TokenLedger::default()` starting child cumulative usage strictly at `0` without charging inherited parent items or `Compaction` summaries, WITHOUT calling `fill_missing_tool_results` or `repair_points_for_indexed_users`).

- [ ] **Step 4: Run chat tests**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p chat --offline`
  Expected: PASS (all `chat` unit and integration tests).

- [ ] **Step 5: Commit**
  ```bash
  git add crates/chat
  git commit -m "feat(chat): add AgentMessage dedup, schema v4 upgrade, TurnAborted repair, turn-anchor compact, and spawn_forked"
  ```

---

### Task 3: Tools — `AgentPath`, V2 `AgentControl` & 5 Model Tools, `ToolScope`, `PermissionDecision::AllowSession` & Attribution Fields

**Files:**
- Create: `crates/tools/src/agent_path.rs`
- Modify: `crates/tools/src/{lib.rs,subagents.rs,registry.rs,bridge.rs,dispatch.rs,permission.rs,preview.rs,rules.rs,tool.rs,tasks.rs,task_logs.rs}`
- Modify: `crates/tools/tests/{subagents.rs,load_skill.rs,bridge.rs}`
- Modify: `crates/tools/src/implementations/bash.rs`, `crates/shell/src/subagents/manager.rs`, `crates/shell/tests/subagent_modules/subagent_task{5,6}.rs`, `crates/tandrio/tests/subagent_config_recovery.rs` and the shell/tandrio callers below.
- Modify (`PermissionPreview` literals): `crates/shell/src/subagents/permission.rs`, `crates/shell/tests/subagent_modules/{subagent_task6,subagent_task8}.rs`, `crates/tandrio/src/tui/{render,scrollback,transcript}.rs`, `crates/tandrio/src/tui/app/tests.rs`, `crates/tandrio/src/tui/app/tests/{permission,subagents}.rs`
- Modify (`PermissionDecision` exhaustive matches): `crates/shell/src/session/{tool_calls,turn}.rs`, `crates/tandrio/src/session_ui/commands.rs`
- Modify (`TaskRecordSnapshot` literals): `crates/shell/src/session/{tasks,compact}.rs`, `crates/shell/tests/rewind.rs`, `crates/tandrio/src/session_ui_tests.rs`, `crates/tandrio/src/tui/app/tests/modals.rs`

**Interfaces:**
- *Consumes:* `Tool`, `ToolContext`, `ToolRunResult`, `MAX_DISPLAY_BYTES`, `InvocationOutcome`.
- *Produces:*
  - `tools::ToolContext { ..., pub turn_id: Option<String> }` + `ToolContext::with_turn_id(mut self, turn_id: Option<String>) -> Self` + default `Tool::parameters_schema(&self) -> serde_json::Value` (calling `crate::schema::generate_schema::<Self::Args>()` by default and invoked by `ToolAdapter::definition()` in `dispatch.rs`)
  - `tools::SessionPolicy::tighten_with(&self, live: &SessionPolicy) -> SessionPolicy` (upgrades `bash_enforcement` to `RequireSandbox` if either requires it, `sandbox_available = self.sandbox_available && live.sandbox_available`, `enforce_workspace_boundary |= live.enforce_workspace_boundary`, intersects canonical `writable_roots`, and appends ONLY `RuleAction::Deny` / `RuleAction::Ask` rules from `live` onto `self.policy.source_rules()` without copying `RuleAction::Allow`)
  - `tools::BashTool::with_can_background_bash(mut self, enabled: bool) -> Self` (schema & execution enforcement) + `BashRegistry` background transfer gate
  - `tools::AgentPath` (`root()`, `parse_absolute(&str)`, `resolve(&self, raw: &str) -> Result<AgentPath, PathError>`, `validate_task_name(&str) -> Result<(), PathError>`, `child(&self, task_name: &str)`, `parent(&self) -> Option<AgentPath>`, `matches_prefix(&self, prefix: &AgentPath) -> bool`, `depth(&self) -> usize` [informational helper only, NO depth limit], `as_str(&self) -> &str`)
  - `tools::PathError::{InvalidPath(String), NonPathId}` (`NonPathId` maps to `not_found`)
  - `tools::AgentStatus::{PendingInit, Running, Completed, Errored, Interrupted, Shutdown}` (`#[serde(rename_all = "snake_case")]`)
  - `tools::AgentMessageMode::{Steer, Queue, Note}` (NO `Default`)
  - `tools::ForkTurns::{All, None}` (`#[default] All`)
  - `tools::WaitBounds { pub min_ms: u64, pub default_ms: u64, pub max_ms: u64 }` (`DEFAULT` = `10_000 / 30_000 / 3_600_000`, `validate(&self) -> Result<(), String>`)
  - `tools::SubagentError::{..., NotResumable(String), NameConflict(String), ResultTooLarge(String)}`
  - `tools::{AgentSpawnResult { pub task_name: String }, AgentSendResult { pub accepted: bool, pub message_id: String }, AgentListRow { pub agent_name: String, pub agent_status: AgentStatus }, AgentListResult { pub agents: Vec<AgentListRow> }, AgentInterruptResult { pub previous_status: AgentStatus }, AgentWaitResult { pub message: String, pub timed_out: bool }}`
  - `tools::AgentSnapshotV2 { pub root_session_id: String, pub session_id: String, pub parent_session_id: String, pub canonical_path: String, pub task_name: String, pub role_name: String, pub status: AgentStatus, pub resident: bool, pub resumable: bool, pub last_turn_id: Option<String>, pub message: Option<String>, pub result_truncated: bool, pub session_path: Option<String>, pub reload_failure: Option<String>, #[serde(default)] pub task_line: Option<String>, #[serde(default, skip_serializing)] pub activity_name: Option<String>, #[serde(default, skip_serializing)] pub activity_summary: Option<String>, #[serde(default)] pub segment_started_at: Option<String> }`
  - `tools::TreeCleanupReport { pub unconfirmed_agent_paths: Vec<String>, pub cleanup_unconfirmed_task_ids: Vec<String>, pub timed_out: bool, pub errors: Vec<(String, String)> }` (with `pub fn is_clean(&self) -> bool` and `pub fn to_shutdown_report(&self) -> ShutdownCleanupReport`)
  - `tools::{ToolScope::{All, AllowSet(BTreeSet<String>)}, V2_AGENT_COORDINATION_TOOLS}` (`intersect`, `without_coordination()`, `allows`)
  - `tools::ToolBridge::{with_tool_scope, with_can_background_bash(self, enabled: bool) -> Self, register_agents(&mut self, control: Arc<dyn AgentControl>, wait_bounds: WaitBounds), agent_control(&self) -> Option<Arc<dyn AgentControl>>}`
  - `tools::AgentControl` async trait (passing `fork_turns: Option<ForkTurns>` on `spawn_agent` so role-level `fork_turns` resolves when omitted, plus `caller_turn_id: Option<&str>` and `caller_call_id: &str` for idempotency/effect correlation on mutating & terminal/event operations, plus `terminate_agent`, `shutdown_descendants`, `snapshots`, `has_open_agents`, `read_transcript`, `list_tree_tasks`, `read_tree_task_log_page`, `kill_tree_task`)
  - 5 V2 tools: `SpawnAgentTool` (`"spawn_agent"`), `SendAgentMessageTool` (`"send_agent_message"`), `InterruptAgentTool` (`"interrupt_agent"`), `ListAgentsTool` (`"list_agents"`), `WaitAgentTool` (`"wait_agent"`)
  - `tools::PermissionDecision::{Allow, AllowSession, Deny, Cancelled}`
  - `tools::PermissionPreview::{source_agent_path: Option<String>, source_session_id: Option<String>}` plus `PermissionPreview::new(call_id: impl Into<String>, summary: impl Into<String>) -> Self`
  - `tools::TaskRecordSnapshot { ..., #[serde(default, skip_serializing_if = "Option::is_none")] pub owner_agent_path: Option<String> }`

- [ ] **Step 1: Write failing unit tests for `AgentPath`, `ToolScope`, V2 tool validation & error categories**
  In `crates/tools/tests/subagents.rs` (preserving existing V1 tests until Task 12), add tests:
  - `agent_path_resolves_arbitrary_depth_and_rejects_traversal_and_raw_ids`:
    ```rust
    assert_eq!(AgentPath::root().resolve("build").unwrap().as_str(), "/root/build");
    let build = AgentPath::parse_absolute("/root/build").unwrap();
    assert_eq!(build.resolve("recovery").unwrap().as_str(), "/root/build/recovery");
    assert_eq!(build.resolve("/root/review").unwrap().as_str(), "/root/review");
    // Depth > 4 is structurally valid (Spec §2: no hardcoded depth limit; only capacity limits depth).
    let deep = AgentPath::parse_absolute("/root/a/b/c/d/e").unwrap();
    assert_eq!(deep.depth(), 5);
    for bad in ["", "/root/build/", ".", "..", "Build", "root", "/root/a//b"] {
        assert!(matches!(build.resolve(bad), Err(PathError::InvalidPath(_))), "{bad}");
    }
    assert!(matches!(build.resolve("0193a2b4-1234-7000-8000-000000000001"), Err(PathError::NonPathId)));
    assert!(!AgentPath::parse_absolute("/root/builder").unwrap().matches_prefix(&build));
    ```
  - `v2_tools_validate_args_and_wait_bounds`:
    - `send_agent_message` omitting `mode` fails deserialization (`invalid_arguments`).
    - `spawn_agent` trims `agent_type` and `fork_turns` so whitespace-only strings (`Some("   ")`) normalize to `None` (default role / `ForkTurns::All`).
    - `spawn_agent` success serializes strictly as `{"task_name":"/root/build"}`; `send_agent_message` returns `AgentSendResult` without body; `list_agents` as `{"agents":[{"agent_name":"/root/build","agent_status":"completed"}]}`; `interrupt_agent` as `{"previous_status":"running"}`; `wait_agent` with `timeout_ms = 500` clamps to `10_000` (calls `AgentControl::wait_agent(10_000, ...)` and prepends clamped actual value in `message`, `timed_out` bool); `timeout_ms = 3_600_001` or `-1` returns `"invalid_arguments"`.
    - `list_agents` exceeding `MAX_DISPLAY_BYTES` (16 KiB) returns `"result_too_large"` with narrower `path_prefix` hint (NOT truncated JSON).
    - `SubagentError::NotResumable("credential_missing".into())` surfaces the specific cause in `"not_resumable"` error message.
  - `tool_scope_intersection_restricts_definitions_and_calls`: verifies `ToolBridge::mvp().with_tool_scope(ToolScope::AllowSet(["read_file".into()]))` omits blocked tools from `tool_definitions()`, rejects direct `call("bash")` with unknown/disallowed tool error, verifies `without_coordination()` excludes all 5 V2 tools (`V2_AGENT_COORDINATION_TOOLS`), and verifies `ToolBridge::mvp().with_can_background_bash(false)` does NOT panic on duplicate `"bash"` registration, omits `"block_until_ms"` from `"bash"`'s published `tool_definitions()` schema, and removes/rejects `"get_task_output"` and `"kill_task"` in both `tool_definitions()` and `call()`.

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools agent_path --offline`
  Expected: FAIL with missing `agent_path` module / `AgentPath`.

- [ ] **Step 3: Implement `agent_path.rs`, `ToolScope`, V2 `AgentControl`, 5 V2 tools, `AllowSession`, `PermissionPreview` & `TaskRecordSnapshot` fields**
  - Create `crates/tools/src/agent_path.rs`: canonical path parser/validator enforcing single non-empty segment `[a-z0-9_]+`, `"root"` reserved except leading `/root`, rejecting `.`, `..`, trailing/empty slashes, uppercase/illegal chars (`PathError::InvalidPath`), and bare non-slash UUID/hex IDs (`PathError::NonPathId`); provide `depth() -> usize` (`/root` = 0, `/root/build` = 1, etc.) with NO depth limit.
  - In `crates/tools/src/tool.rs` & `crates/tools/src/rules.rs`: add `pub turn_id: Option<String>` and `.with_turn_id(...)` to `ToolContext`; implement `SessionPolicy::tighten_with(&self, live: &SessionPolicy) -> SessionPolicy` (combining `bash_enforcement` to `RequireSandbox` if either side requires it, `sandbox_available = self.sandbox_available && live.sandbox_available`, `enforce_workspace_boundary |= live.enforce_workspace_boundary`, intersecting `writable_roots`, and merging ONLY `RuleAction::Deny` and `RuleAction::Ask` rules from `live` onto `self.policy` so a looser `live` `Allow` rule never relaxes the saved ceiling; include focused unit tests in `rules.rs`).
  - In `crates/tools/src/subagents.rs`: define V2 types (`AgentStatus` 6 variants, `AgentMessageMode`, `ForkTurns`, `WaitBounds`, `AgentSpawnResult`, `AgentSendResult`, `AgentListRow`, `AgentListResult`, `AgentInterruptResult`, `AgentWaitResult`, `AgentSnapshotV2`, `TreeCleanupReport`, `AgentControl` trait, `ToolScope`, `V2_AGENT_COORDINATION_TOOLS`, and 5 `#[serde(deny_unknown_fields)]` arg structs + `Tool` impls) cleanly alongside V1 symbols; make `WaitAgentTool`'s model-facing description explicitly state that it waits only for agent activity (plus `/root` user input or timeout) and is **not** woken by background Bash completions (child or caller-own), guiding the model to call `get_task_output` or use a shorter `timeout_ms` when also waiting on its own background Bash command; trim `agent_type` and `fork_turns` in `SpawnAgentArgs` (normalizing blank strings to `None`), parse `fork_turns` as `Option<ForkTurns>` (`None | Some("all" | "none")`) without pre-defaulting to `ForkTurns::All`, reject ANY explicit `model` (including `"inherit"` and blank/whitespace strings) immediately when `fork_turns == Some(ForkTurns::All)` in `SpawnAgentTool::run`, and forward `(fork_turns, args.model)` to `AgentTreeManager::spawn_agent` when `fork_turns.is_none()` so role-level `fork_turns` resolves before the `all` + `model` check; change `SubagentError::NotResumable(String)` and map `NameConflict` -> `"name_conflict"` and `ResultTooLarge` -> `"result_too_large"`; require the runtime-issued `ctx.call_id` before mutation and pass `(ctx.turn_id.as_deref(), call_id)` into `AgentControl` (`spawn_agent`, `send_agent_message`, `interrupt_agent`).
  - In `crates/tools/src/{registry,bridge,deferred}.rs` and `crates/tools/src/implementations/{tool_search,tool_call}.rs`: keep `ToolScope` as the execution ceiling. `definitions()` describes the live executable registry for root and `none`; `all` builds its sampling request from the captured `ForkRequestSurface` instead. Refresh MCP/skill implementations under the same ceiling. Anchor direct-vs-deferred (`hidden_deferred`) classification for `all` to the inherited declared-name set (never child `plan_surface()`), passing that optional inherited declared-name set into direct-call deferral checks, `tool_search`, and `resolve_deferred_tool_call` so parent-deferred tools remain discoverable/callable via `tool_search` + `tool_call` under narrow roles and parent-inline tools stay directly callable after MCP refresh. Check the actual target before access preparation, approval, and prepared execution, both for direct calls and for `tool_call` dispatch of a target found by `tool_search`. Distinguish refusals: return an explicit disallowed-tool error (never `unknown tool`) when a visible or bridged tool is blocked by the execution ceiling; return an unavailable-tool error when allowed by ceiling but absent after refresh; return `unknown tool` when undeclared and non-executable. Register coordination tools only when executable; a copied declaration does not require a corresponding executable registration.
  - In this same commit migrate every old unit-variant constructor/pattern of `NotResumable` in `crates/shell/src/subagents/manager.rs`, `crates/tools/tests/subagents.rs`, `crates/shell/tests/subagent_modules/subagent_task{5,6}.rs`, and `crates/tandrio/tests/subagent_config_recovery.rs`. Supply a reason at construction and assert the category or specific reason as appropriate. Locate remaining uses with `rg 'SubagentError::NotResumable' crates`.
  - Enforce `can_background_bash` in `BashTool::run` (reject supplied `block_until_ms` when disabled) and in `BashRegistry` (reject host `BackgroundActiveBash` transfer); leave foreground Bash usable when allowed. `ToolBridge::with_can_background_bash` replaces the local Bash registration in place, strips background properties/guidance from its schema/description, and removes `get_task_output` / `kill_task` from the executable registry when disabled. These changes affect generated declarations for root and `none` only; they must not rewrite the inherited declaration list used for `all`.
  - In `crates/tools/src/permission.rs`: add `"spawn_agent"`, `"send_agent_message"`, `"interrupt_agent"`, `"list_agents"`, `"wait_agent"` to `AUTO_ALLOW_TOOLS`; add `PermissionDecision::AllowSession` (updating exhaustive matches in `tools`, `shell/src/session/{tool_calls,turn}.rs` including `authorize_skill_read` mapping `AllowSession => Ok(())`, and `tandrio/src/session_ui/commands.rs`); add `pub source_agent_path: Option<String>` and `pub source_session_id: Option<String>` plus `PermissionPreview::new(...)` to `PermissionPreview`, updating all 24 literal sites across `tools`, `shell`, and `tandrio`.
  - In `crates/tools/src/{tasks,task_logs}.rs`: add `#[serde(default, skip_serializing_if = "Option::is_none")] pub owner_agent_path: Option<String>` to `TaskRecordSnapshot` and update all literal constructions (`None` by default) in `tools`, `shell`, and `tandrio`.

- [ ] **Step 4: Run tools tests & workspace compile check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/tools crates/shell/src/subagents/manager.rs crates/tandrio/tests/subagent_config_recovery.rs \
    crates/shell/src/subagents/permission.rs crates/shell/src/session/tool_calls.rs crates/shell/src/session/turn.rs crates/shell/src/session/tasks.rs crates/shell/src/session/compact.rs crates/shell/tests/rewind.rs crates/shell/tests/subagent_modules \
    crates/tandrio/src/session_ui/commands.rs crates/tandrio/src/session_ui_tests.rs crates/tandrio/src/tui/render.rs crates/tandrio/src/tui/scrollback.rs crates/tandrio/src/tui/transcript.rs crates/tandrio/src/tui/app/tests.rs crates/tandrio/src/tui/app/tests/permission.rs crates/tandrio/src/tui/app/tests/subagents.rs crates/tandrio/src/tui/app/tests/modals.rs
  git commit -m "feat(tools): add AgentPath, V2 AgentControl tools, ToolScope, AllowSession, and path attribution fields"
  ```

---

### Task 4: Agent — `RoleCatalog`, `AgentRole`, Effective `AgentCapabilities` & Dynamic V2 Prompts + Fork Boundary Copy

**Files:**
- Modify: `crates/agent/Cargo.toml` (add `serde = { workspace = true }` with `derive`)
- Create: `crates/agent/src/roles.rs`, `crates/agent/src/roles_md.rs`
- Create: `crates/agent/src/builtin-agents/{default,explorer,reviewer}.md`
- Create: `crates/agent/templates/multiagent-v2.md`
- Modify: `crates/agent/templates/prompt.md:14-20`
- Modify: `crates/agent/src/config.rs`
- Modify: `crates/agent/src/prompt.rs:180-215`
- Modify: `crates/agent/src/builder.rs:12-74`
- Modify: `crates/agent/src/lib.rs:1-14`
- Modify: `crates/agent/tests/prompt.rs`

**Interfaces:**
- *Consumes:* `tools::{ToolBridge, ToolScope, WaitBounds}`, `protocol::ThinkingLevel`, `serde::{Serialize, Deserialize}`.
- *Produces:*
  - `agent::AgentRole { pub name: String, pub description: String, pub instructions: String, pub allowed_tools: Option<Vec<String>>, pub disallowed_tools: BTreeSet<String>, pub default_model: Option<String>, pub default_reasoning_effort: Option<ThinkingLevel>, pub fork_turns: Option<ForkTurns>, pub output: Option<RoleOutputSchema>, pub can_delegate: bool, pub can_background_bash: bool, pub max_turns: Option<u32>, pub prompt_mode: Option<PromptMode> }` (`#[derive(Serialize, Deserialize)]`)
  - `agent::RoleOutputSchema` (flat object key-value schema: `string` | `number` | `boolean` | literal string union enum, all declared keys required) + `agent::validate_role_output_json(schema: &RoleOutputSchema, raw_text: &str) -> Result<(), String>`
  - `agent::RoleCatalog` (`builtin() -> Self` embedding `crates/agent/src/builtin-agents/{default,explorer,reviewer}.md` via `include_str!`, `register(&mut self, role: AgentRole) -> Result<(), String>`, `upsert_custom(&mut self, role: AgentRole)` for TOML rejecting built-in overrides, `upsert_md_override(&mut self, role: AgentRole)` allowing project/user `.md` overrides of built-ins, `get(&self, name: &str) -> Option<&AgentRole>`, `roles(&self) -> Vec<&AgentRole>`)
  - `agent::discover_roles_with_precedence(...)` (6-layer load order: `project .tandrio/agents/*.md` > `project .agents/agents/*.md` > `user $TANDRIO_HOME/agents/*.md` > `user ~/.agents/agents/*.md` > `config.toml` > embedded built-ins; bad `.md` files warn-and-skip)
  - `agent::ModelOptionInfo { pub token: String, pub reasoning_efforts: Vec<ThinkingLevel> }`
  - `agent::AgentCapabilities { pub self_path: String, pub role_name: String, pub role_instructions: String, pub registered_tools: BTreeSet<String>, pub can_background_bash: bool, pub max_resident_subagents: usize, pub wait_bounds: WaitBounds, pub available_roles: Vec<AgentRole>, pub available_models: Vec<ModelOptionInfo> }` for generating root and `none` prompts. The ordered `all` request snapshot and effective execution ceiling are separate inputs, not inferred from `registered_tools`.
  - `agent::AgentBuilder::with_capabilities(mut self, caps: AgentCapabilities) -> Self`
  - `agent::render_v2_system_prompt(cwd: &Path, definition: &AgentDefinition, now: NaiveDate, capabilities: Option<&AgentCapabilities>) -> String`
  - `agent::render_fork_boundary_message(agent_path: &str, session_id: &str, role_name: &str, execution_summary: Option<&str>) -> String` (or equivalent optional/explicit parameter carrying the immutable execution restrictions inside `<fork_context ...>`)

- [ ] **Step 1: Write failing prompt and capability tests**
  In `crates/agent/tests/prompt.rs`, add tests:
  - `v2_prompt_reflects_exact_registered_tools_roles_and_models`:
    - When `AgentCapabilities.registered_tools` omits `spawn_agent`/`bash` (e.g. `"explorer"` read-only leaf role), rendered prompt omits delegation instructions and lists ONLY registered tools, configured roles, and available models/efforts.
    - When `spawn_agent` is in `registered_tools`, rendered prompt includes canonical addressing (`/root/...`), `max_resident_subagents`, exact `wait_bounds`, all three `send_agent_message` modes (`steer`, `queue`, `note`, plus `/root` allows only `note`), and shared workspace warning.
  - `fork_boundary_message_contains_required_spec_copy`:
    ```rust
    let boundary = agent::render_fork_boundary_message("/root/build", "sess-123", "default", Some("Allowed tools: read_file; ask_user unavailable; foreground-only Bash."));
    assert!(boundary.contains("以下为派生时继承的父会话历史，截至本次派生调用；此后为本会话自己的内容"));
    assert!(boundary.contains("/root/build"));
    assert!(boundary.contains("sess-123"));
    assert!(boundary.contains("default"));
    assert!(boundary.contains("ask_user unavailable"));
    assert!(boundary.contains("继承的工具调用只是历史记录，活的工具会话和进程句柄不继承；未返回结果的调用在父会话继续跑，`interrupted` 只表示继承到此为止，不代表父会话的工具失败了"));
    ```

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p agent v2_prompt_reflects --offline`
  Expected: FAIL with missing `AgentCapabilities` / `render_fork_boundary_message`.

- [ ] **Step 3: Implement `roles.rs`, `multiagent-v2.md`, `serde` Cargo dep, `AgentBuilder` & `prompt.rs` helpers**
  - In `crates/agent/Cargo.toml`: add `serde = { workspace = true, features = ["derive"] }`.
  - Create `crates/agent/src/builtin-agents/{default,explorer,reviewer}.md` (3 embedded built-in roles; built-in `worker` removed as redundant with `default`, and never write these into `~/.tandrio/`):
    - `default.md`: omits `fork_turns` (global default `all`), all tools, inherits effort, no `output`, `can_delegate: true`, `can_background_bash: true`.
    - `explorer.md`: `[read_file, list_dir, grep]`, `thinking-level: low`, `fork_turns: none`, no `output`, `can_delegate: false`, `can_background_bash: false`.
    - `reviewer.md`: `[read_file, list_dir, grep, bash, tool_search, tool_call, spawn_agent, wait_agent, list_agents]`, `thinking-level: high`, `fork_turns: none`, `can_delegate: true`, `can_background_bash: false`, no `output` (free-text verdict + prioritized P0-P3 findings with file/line references; `output` JSON Schema validation remains available for custom roles).
  - Create/align `crates/agent/src/roles.rs` & `roles_md.rs`: `AgentRole`, flat-object `RoleOutputSchema` (`string` | `number` | `boolean` | literal string union enum, all declared keys required), `validate_role_output_json`, `RoleCatalog::builtin()` loading the 3 embedded `.md` files via the shared Markdown parser (removing built-in `worker` and updating existing tests referencing built-in `worker`), `ModelOptionInfo`, and `AgentCapabilities`. In `roles_md.rs`: parse `tools`/`allowed_tools`, `disallowed_tools`, `model`/`default_model`, `thinking-level`/`default_reasoning_effort` (7-level vocabulary `off`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`), `fork_turns` (`all` | `none`), `output`, `prompt_mode` (`extend` | `full`), `max_turns`, `can_delegate` (default `false`), and `can_background_bash` (derived from bash availability when omitted); Markdown body populates `instructions`. Enforce `.md` validation (non-empty `name == file_stem` matching `[a-z0-9_-]+` max 64 chars excluding `root`, non-empty `description`, valid `fork_turns`/`thinking-level`/`prompt_mode`/flat-object `output`, and allowlist built-in tool names existing in the known built-in tool registry while permitting dynamic MCP tool names), emitting a warning diagnostic that explicitly identifies the skipped path, role name, and whichever lower-precedence or built-in layer takes effect via fallback, and skipping invalid `.md` files without failing startup. Support `upsert_md_override` (near layer wins across the 6 layers) while keeping `upsert_custom` rejecting TOML overrides of built-ins.
  - Make the template's tool and long-job guidance capability-dependent for generated prompts (root and `none`), including foreground-only Bash without background arguments or task tools, and any role `output` JSON requirement. Match those generated prompts to the live schema. For `all`, bypass `AgentBuilder` prompt rendering and `PromptMode::Full` / `custom_system_prompt`, keeping the inherited system prompt unchanged even when it describes unavailable capabilities.
  - Create `crates/agent/templates/multiagent-v2.md` documenting V2 addressing (no artificial depth cap beyond resident slots), `fork_turns` (`explicit > role > all`), `steer`/`queue`/`note` (`/root` note-only rule), shared workspace ownership, and Bash per-session isolation.
  - In `crates/agent/src/prompt.rs` & `builder.rs`, validate `registered_tools` against the live tool declarations when generating a prompt, render `Available roles` inside the **system prompt** (NOT inside `spawn_agent`'s tool description JSON, keeping `tools` schema stable for prompt caching) with each role's `name`, `description`, and concise notes for configured `default_model`, `default_reasoning_effort`, `fork_turns`, and `output`. Provide an explicit inherited-prompt path that bypasses that rendering for `all` on creation and reload. Render the Spec §2.1 boundary as `<fork_context ...>...</fork_context>` placed at the end of inherited history, embedding child identity, role name (without injecting role duties), immutable execution restrictions (executable tools / `ask_user` unavailable / delegation & foreground-only Bash restrictions / role `output` JSON format if set — preserved across multi-turn compactions), and the inherited-tool-call notice; the trailing `AgentMessage(Followup)` carries the exact user task and remains the compaction anchor.

- [ ] **Step 4: Run agent tests & workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p agent --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/agent
  git commit -m "feat(agent): add RoleCatalog, AgentCapabilities, dynamic V2 prompts, and fork boundary copy"
  ```

---

## Phase 2: Core MultiAgent V2 Tree Runtime (`crates/shell`)

### Task 5: Shell Session Foundations — `SessionActor` Delivery/Turn Chaining, Fork Snapshot, `compact.rs` Migration, Task Correlation, Scoped `ChildPermissionHandle` & Mock Sync

**Files:**
- Modify: `crates/shell/src/session/{commands,events,mod,actor,turn,tool_calls,handle,spawn,compact}.rs`
- Modify: `crates/shell/src/subagents/{permission,config}.rs`
- Modify (`PersistedChildConfig` / `ChildSessionConfig` literal callers across crates):
  - `crates/shell/tests/subagents.rs`
  - `crates/shell/tests/subagent_modules/subagent_task{5,6,8}.rs`
  - `crates/tandrio/src/subagent_resolve.rs`
  - `crates/tandrio/tests/{cli_config,subagent_config_recovery}.rs`
  - `crates/tandrio/src/tui/app/tests/subagents.rs`
- Modify (`TaskStarted`/`TaskCompleted` `correlation: Option<AgentEventCorrelation>`):
  - `crates/shell/tests/{background_tasks,tool_lifecycle,turn_loop}.rs`
  - `crates/tandrio/src/{headless,session_ui_tests}.rs`, `crates/tandrio/src/session_ui/{runtime,event_loop}.rs`, `crates/tandrio/src/tui/{transcript,turn_status}.rs`, `crates/tandrio/src/tui/app/session_view.rs`
- Modify (all exhaustive `SessionCommand` match loops and `cmd_rx.try_recv()` assertions): `crates/tandrio/src/session_ui_tests.rs`

**Interfaces:**
- *Consumes:* `protocol::{AgentMessageDraft, AgentMessageItem, ConversationItem}`, `tools::{AgentStatus, AgentMessageMode, ForkTurns, WaitBounds, ToolScope, SessionPolicy, PermissionDecision, PermissionPreview}`, `agent::{AgentRole, RoleCatalog}`, `chat::last_turn_anchor_index`.
- *Produces:*
  - `shell::session::NextAgentTurn` and `shell::session::AgentInboxDrainer` trait:
    ```rust
    pub struct NextAgentTurn {
        pub turn_id: String,
        pub origin_message_id: Option<String>,
        pub execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>,
    }

    #[async_trait]
    pub trait AgentInboxDrainer: Send + Sync {
        async fn drain_ready(
            &self,
            for_running_turn: bool,
            close_if_empty: bool,
            turn_id: &str,
        ) -> Result<usize, String>;
        fn on_sampling_submitted(&self, message_ids: &[String]);
        fn on_turn_finished_and_claim_next(
            &self,
            finished_turn_id: &str,
            outcome: &TurnOutcome,
            allow_chain: bool,
        ) -> Option<NextAgentTurn>;
    }
    ```
    mounted optionally on `TurnCtx` and stored on `SessionActor` for atomic turn-end completion + `Queue` chaining.
  - `TurnCtx::current_turn_id: Arc<Mutex<Option<String>>>` (independent of `TurnCtx::change_turn`, which retains `prompt_index.to_string()` / `""` for `tasks_coordinator` and `actor.rs:261`) + `TurnCtx::live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>` and `SessionHandle::update_live_policy(&self, policy: SessionPolicy)`
  - `TurnRequest::AgentWake { turn_id: String, origin_message_id: Option<String>, execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>> }` (or concrete `ExecutionPermit` handle held on `RunningTurn` / turn supervisor so panics/aborts release the execution slot automatically on `Drop`)
  - `SessionCommand::DrainAgentInbox { wake_if_idle: bool, turn_id: Option<String>, origin_message_id: Option<String>, execution_permit: Option<Arc<dyn std::any::Any + Send + Sync>>, accept: oneshot::Sender<Result<String, String>> }`
  - `SessionCommand::SnapshotForFork` / `ForkSnapshot` carry conversation items, mid-turn state, session path, child config, and the model-call origin keyed to `(turn_id, call_id)` / sampling request generation. `ForkRequestSurface` contains `effective_system_prompt: String` (final `System` after `attach_extension_context`), `ordered_tool_specs: Vec<ToolSpec>`, `inherited_environment_context: Option<String>`, `effective_route: PersistedRouteSettings` (or `RouteSnapshot`), and `effective_thinking_level: Option<ThinkingLevel>`; share the immutable surface across sibling calls from the same response, and release superseded batch surfaces with bounded cleanup once their tool batches settle. Do not use a later request's surface. A host-initiated fork without a model-call origin captures the effective request surface at its actor snapshot boundary.
  - `AgentEventCorrelation { pub root_session_id: String, pub parent_session_id: Option<String>, pub session_id: String, pub agent_path: String, pub turn_id: Option<String>, pub tool_call_id: Option<String> }` attached as `correlation: Option<AgentEventCorrelation>` on `SessionEvent::{TaskStarted, TaskCompleted}` (keeping V1 `SubagentUpdated`/`SubagentTranscript` until Task 12 cutover)
  - `ChildPermissionHandle::new(inner, agent_path: String, session_id: String, waiting_counter: Option<Arc<AtomicUsize>>)` with isolated local `grants: Mutex<HashSet<PermissionGrant>>`, `AllowSession` local capture, and RAII `PermissionWaitGuard`
  - Persist `can_background_bash` in the effective role ceiling.
  - `PersistedChildConfig` and `ChildSessionConfig` carry `effective_tool_scope`, `can_delegate`, `can_background_bash`, effective `fork_turns`, `output: Option<RoleOutputSchema>`, and `fork_request_surface` reference / optional surface (`Some` for new `all` stored via write-once sidecar, `None` for `none`) alongside the V2 role/route/budget fields; add `ReloadConfigError::MissingForkSurface` (`missing_fork_surface`) to `crates/shell/src/subagents/config.rs`. `ChildSessionConfig` also keeps runtime-only `initial_items`, never serialized to `PersistedChildConfig`.

- [ ] **Step 1: Write failing tests for `AllowSession` isolation, waiting guard, real-user priority, turn budget & `compact.rs` parity**
  In `crates/shell/src/subagents/permission.rs` (`#[cfg(test)] mod tests`), add `child_permission_allow_session_isolates_grants_and_tracks_waiting_counter` (Review Focus #3):
  ```rust
  #[tokio::test]
  async fn child_permission_allow_session_isolates_grants_and_tracks_waiting_counter() {
      let parent = Arc::new(ScriptedSessionDecisionPerm::new(PermissionDecision::AllowSession));
      let counter_a = Arc::new(AtomicUsize::new(0));
      let child_a = ChildPermissionHandle::new(parent.clone(), "/root/build".into(), "sess-a".into(), Some(counter_a.clone()));
      let child_b = ChildPermissionHandle::new(parent.clone(), "/root/review".into(), "sess-b".into(), None);
      let grant = PermissionGrant::Command { command: "cargo test".into() };
      let preview = PermissionPreview::new("c1", "run cargo test");
      let decision = child_a.request_preview("bash", &preview, Some(grant.clone())).await;
      assert_eq!(decision, PermissionDecision::Allow);
      assert_eq!(counter_a.load(Ordering::SeqCst), 0);
      assert!(child_a.is_granted(&grant));
      assert!(!parent.is_granted(&grant));
      assert!(!child_b.is_granted(&grant));
      assert_eq!(parent.last_preview_path().as_deref(), Some("/root/build"));
      assert_eq!(parent.last_preview_session_id().as_deref(), Some("sess-a"));
      parent.set_bypass(true);
      assert!(child_a.bypass());
      parent.set_bypass(false); // Live tightening takes effect immediately.
      assert!(!child_a.bypass());
  }
  ```
  In `crates/shell/src/session/turn.rs` tests, add `agent_wake_drains_inbox_with_delivery_timing_user_priority_idle_guard_and_budget` verifying:
  - `TurnRequest::AgentWake` drains triggering envelopes via `ctx.inbox_drainer.drain_ready(false, false, &turn_id).await` in `spawn_turn_supervisor` before `process_conversation_turn`, sets `PreparedTurnInput { persisted_prompt_index: None, content: String::new(), images: Vec::new(), skill_invocation: None, is_background_wake: true }` so `process_conversation_turn` never inserts `ConversationItem::User` or allocates `prompt_index` or calls `rewind.begin_prompt`, keeps supervisor `rewind.finalize()` a clean no-op (`current == None`), sets `current_turn_id` to `AgentWake.turn_id` while leaving `change_turn` empty (`""`), and releases its RAII `execution_permit` on empty/error drain, panic/abort, or normal completion; additionally, right when `process_conversation_turn` clears auto/hard compaction and calls `ctx.sampler.submit_with_token_estimate(...)`, it extracts all `ConversationItem::AgentMessage(m)` `message_id`s from the submitted `req.items` and invokes `drainer.on_sampling_submitted(&message_ids)` (and does NOT invoke it before a compaction retry).
  - `DrainAgentInbox { wake_if_idle: false, .. }` sent while a turn (`self.running.is_some()`), `run_manual_compact`, `poll_rewind`, or `drive_delete_hook` is active returns `Ok` as a strict no-op without writing into an open tool group, leaving items in `NodeInbox` for `inject_at_safe_point`.
  - `inject_at_safe_point` runs `inject_pending_steers` BEFORE `inbox_drainer.drain_ready(...)`, passing `close_if_empty = false` to `inject_pending_steers` when `ctx.inbox_drainer.is_some()` so `run.injection_closed` is NOT prematurely set before agent steers are checked:
    - If `user_injected == true`, `drain_ready(true, false, turn_id)` runs and drains ready `Note`/`TurnResult`/`Steer` items into the continuing turn alongside the user steer;
    - If `user_injected == false` and `close_if_empty == true`, `drain_ready(true, true, turn_id)` returns `0` if only `Note`/`Queue`/`TurnResult` exist (keeping turn idle-ending and then closing `SessionActor` injection cleanly), while a pending Agent `Steer` keeps the turn open (`run.injection_closed` remains `false`) and drains eligible notes, results, and steers together in sequence order.
  - `max_turns = 100` is strictly enforced even across in-turn `steer`, returning `MaxTurnsReached { limit: 100 }`.

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell child_permission_allow_session --offline`
  Expected: FAIL with signature mismatch on `ChildPermissionHandle::new`.

- [ ] **Step 3: Implement `SessionActor` inbox/fork/chaining plumbing, `compact.rs` notice migration, `ChildPermissionHandle`, `PersistedChildConfig` v2 & `tandrio` compile sync**
  - Update `crates/shell/src/session/tool_calls.rs`: add `"spawn_agent" | "send_agent_message" | "wait_agent" | "interrupt_agent" | "list_agents" => MutationLockKey::None`; on `PermissionDecision::AllowSession`, insert `grant` via `ctx.permission.grant(g)` and proceed as `Allow` (making root and child symmetric without leaking child grants upstream); compute `effective_policy = match &ctx.live_root_policy { Some(live) => ctx.policy.tighten_with(&live.read().unwrap()), None => ctx.policy.clone() }` inside BOTH `preflight_one` and `execute_prepared` (after approval / lock wait, rejecting on any newly tightened `Deny` or missing sandbox requirement even over local grants or bypass, and setting `ReadPathGuard`/`WritePathGuard` on the tightened `effective_policy`); populate `ToolContext::with_turn_id(...)` in `execute_prepared` using `ctx.current_turn_id` (falling back to user `prompt_id` or `None`).
  - Update `crates/shell/src/session/commands.rs`, `events.rs`, `mod.rs`, `spawn.rs`, `handle.rs`: add `AgentEventCorrelation`, add `correlation: Option<AgentEventCorrelation>` on `TaskStarted`/`TaskCompleted` (updating all construction & pattern-match sites across `shell` and `tandrio`), add `ForkSnapshot`, `NextAgentTurn`, `AgentInboxDrainer`, `TurnCtx::{current_turn_id, live_root_policy}`, `TurnRequest::AgentWake`, `SessionCommand::DrainAgentInbox`, `SessionCommand::SnapshotForFork`, and `SessionHandle` helpers (`drain_agent_inbox`, `snapshot_for_fork`, `update_live_policy`).
  - At or immediately before `submit_for_turn` (before `StreamToolDispatcher` can dispatch any streaming tool call), capture `ForkRequestSurface` (`effective_system_prompt` already post-`attach_extension_context`, final ordered `Vec<ToolSpec>`, parent `<environment_context>`, and effective route/effort) from the assembled request. Key the snapshot to `(turn_id, call_id)` / sampling request generation across multi-step turn loops so sibling calls share it and later steps or registry refreshes cannot mutate earlier batches; include a regression where the registry changes between sampling and `spawn_agent`. Do not capture from a compaction-only request or recalculate from `ToolBridge` at tool-call time. When `ForkRequestSurface` is active (`fork_turns == All`), pass empty `extension_context` in `turn.rs` / `compact.rs` (preventing double `attach_extension_context` onto `System`), disable `system_prompt_spec` / `update_system_prompt` in `reload.rs`, and pass the inherited declared-name set to direct-call deferral checks, `tool_search`, and `resolve_deferred_tool_call`.
  - Update `crates/shell/src/session/actor.rs`: handle `DrainAgentInbox` & `SnapshotForFork` (`is_mid_turn = self.running.is_some()`) across ALL 4 select loops (`run`, `run_manual_compact`, `poll_rewind`, `drive_delete_hook`) and `nack_unprocessed`: inside `run_manual_compact`, `poll_rewind`, and `drive_delete_hook`, treat `DrainAgentInbox { wake_if_idle: false, .. }` as a strict `Ok` no-op (returning `Ok` so items stay in `NodeInbox`) and never launch concurrent `AgentWake` turns until the nested operation finishes and reaches `maybe_start_next`; inside main `run()`, flush directly to `chat` ONLY when `self.running.is_none()`. On `AgentWake`, set `current_turn_id` to `AgentWake.turn_id` (preserving `change_turn` semantics for user prompts), run turn with `is_synthetic_wake = true`, and hold `execution_permit` on `RunningTurn`/supervisor (auto-dropped on completion, panic, or `worker_abort`). In `complete_running_turn()`, **before** going idle or dropping the old turn's `ExecutionPermit`, call `inbox_drainer.on_turn_finished_and_claim_next(&run.prompt_id, &outcome, allow_chain)` (`allow_chain` is `false` on `Shutdown`/`Delete` or non-child `Cancel`, and preserves `resume_queue_after_cancel` semantics on child `Cancel` / normal finish) so terminal recording + permit handoff + next `TurnRequest::AgentWake` scheduling are atomic; also tighten policy via `live_root_policy` before handling `SessionCommand::BackgroundActiveBash` -> `bridge.bash.transfer().await`.
  - Update `crates/shell/src/session/turn.rs`: in `spawn_turn_supervisor` (`crates/shell/src/session/turn.rs:1231-1270`), handle `TurnRequest::AgentWake { turn_id, .. }` by calling `ctx.inbox_drainer.as_ref().ok_or(...)?.drain_ready(false, false, &turn_id).await` BEFORE entering `process_conversation_turn` to persist triggering queued/steered/note envelopes into `chat` (returning `TurnOutcome::Error` / `TurnOutcome::Empty` and releasing `ExecutionPermit` via RAII guard if draining fails or yields zero items when no prior items need sampling), and construct `PreparedTurnInput` with `persisted_prompt_index: None, content: String::new(), images: Vec::new(), skill_invocation: None, is_background_wake: true` (or renamed `is_synthetic_wake: true`) so `process_conversation_turn` NEVER calls `ctx.chat.reserve_prompt_index()`, NEVER calls `ctx.rewind.begin_prompt(index)`, NEVER pushes a synthetic `ConversationItem::User`, and `rewind.finalize()` at supervisor exit remains a clean no-op (`current == None`). After passing the auto/hard compaction checks right at `ctx.sampler.submit_with_token_estimate(...)` (`turn.rs:762`, never prematurely on a compaction-retry loop), if `let Some(drainer) = &ctx.inbox_drainer`, collect all `m.message_id.clone()` from `ConversationItem::AgentMessage(m)` items in the actually submitted `req.items` and call `drainer.on_sampling_submitted(&message_ids)`. In `inject_at_safe_point`, when `ctx.inbox_drainer.is_some()`, call `let user_injected = inject_pending_steers(ctx, turn_key, false)?;` FIRST (never closing `run.injection_closed` before `inbox_drainer` runs), then call `let agent_injected = drainer.drain_ready(true, close_if_empty && !user_injected, turn_id).await?;`, and ONLY when `close_if_empty && !user_injected && agent_injected == 0` close the turn's injection on `SessionActor` (e.g., via `lease_pending_steers(target, true)` or explicit close) so an Agent `Steer` that extends the turn leaves `run.injection_closed == false` and a user steer that extends the turn drains eligible `Note`/`TurnResult` items together; return `Ok(user_injected || agent_injected > 0)`. Also return `MaxTurnsReached` promptly when `next_turn > limit`; rely on `on_turn_finished_and_claim_next` for clean next-turn handoff with reset 100-loop budget instead of re-entering budgetless loops; handle `PermissionDecision::AllowSession => Ok(())` in `authorize_skill_read`.
  - Update `crates/shell/src/session/compact.rs`: migrate ALL 8 `SubagentNotice` retention/compaction sites (lines 214, 244, 253, 336, 348, 495, 563, 1244, plus tests around 1942–2071) to also extract `notice_seq` from `ConversationItem::AgentMessage(m) => Some(m.notice_seq)`, and switch `project_priced_skeleton_shrink` (`crates/shell/src/session/compact.rs:898`) and all anchor lookups in `crates/shell/src/session/compact.rs` (lines 331, 342, 898) to `chat::last_turn_anchor_index` so text-only child models shrink the post-`Followup` working tail identically to `fit_skeleton_working_tail`.
  - Rewrite `crates/shell/src/subagents/permission.rs` so `ChildPermissionHandle` keeps per-session `grants: Mutex<HashSet<PermissionGrant>>`, delegates `bypass`/`accept_edits` reads only, increments/decrements optional `waiting_counter: Arc<AtomicUsize>` via RAII `Drop` guard around `self.inner.request_preview(...)`, intercepts `PermissionDecision::AllowSession` to grant locally and return `Allow`, and populates `source_agent_path`, `source_session_id`, and `source_agent_id = Some(session_id.clone())` on `PermissionPreview`.
  - Define a caller-taint interface using the existing checkpoint for user turns and a separate recorder keyed by stable `(session_id, turn_id, tool_call_id)` for agent wakes. Test the interface with an in-memory recorder here. Task 6 supplies its versioned store and Task 9 wires it at acceptance. Bind the origin when dispatching the tool. Persist a provisional mark before the mutation, finalize it on acceptance, and remove only this call's provisional mark on confirmed pre-accept failure. Keep an unresolved mark conservative on storage failure. User rewind checks the originating user checkpoint; agent wakes create no user rewind point. Record nested calls in their own initiating session even after the root prompt ends.
  - Give child actors the shared `live_root_policy` source alongside their saved permission ceiling (`ctx.policy.tighten_with(&live)`), evaluating both at tool preflight and rechecking at execution/transfer after any approval or wait. A denial or sandbox requirement from either takes precedence over existing local grants and bypass shortcuts. Task 13 reconnects reloaded actors to this source.
  - Update `crates/shell/src/subagents/config.rs` and all config constructors for the execution ceiling and optional `fork_request_surface`. Keep staged initial history runtime-only.
  - Update ALL exhaustive `SessionCommand` match loops / `cmd_rx.try_recv()` assertions and `Task*` pattern matches in `crates/tandrio/src/session_ui_tests.rs` (handling `DrainAgentInbox` and `SnapshotForFork`) plus `TaskStarted`/`TaskCompleted` fields in `crates/tandrio/src/{headless,session_ui/*,tui/*}`.

- [ ] **Step 4: Run shell tests and workspace compile check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell permission --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell agent_wake_drains_inbox --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell compact --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/shell crates/tandrio/src/session_ui_tests.rs crates/tandrio/src/headless.rs crates/tandrio/src/subagent_resolve.rs \
    crates/tandrio/src/session_ui crates/tandrio/src/tui/transcript.rs crates/tandrio/src/tui/turn_status.rs \
    crates/tandrio/src/tui/app/session_view.rs crates/tandrio/src/tui/app/tests/subagents.rs \
    crates/tandrio/tests/cli_config.rs crates/tandrio/tests/subagent_config_recovery.rs
  git commit -m "feat(shell): add DeliveryTiming inbox draining, turn chaining, compact retention, AllowSession child perm, and Task correlation"
  ```

---

### Task 6: Shell Persistence & Recovery — V2 Tree Metadata Store (`version: 2`), Graph Integrity & Crash Normalization

**Files:**
- Modify: `crates/shell/src/subagents/store.rs`
- Create: `crates/shell/src/subagents/boot.rs`
- Modify: `crates/shell/src/subagents/mod.rs`

**Interfaces:**
- *Consumes:* `tools::{AgentPath, AgentStatus, ForkTurns, SubagentError}`, `super::config::{ChildConfigResolver, PersistedChildConfig, ReloadConfigError}`.
- *Produces:*
  - `shell::subagents::AgentRecordV2 { pub version: u32, pub root_session_id: String, pub session_id: String, pub parent_session_id: String, pub canonical_path: String, pub task_name: String, pub role_name: String, pub fork_turns: ForkTurns, pub last_turn_id: Option<String>, pub turn_effects: Vec<TurnEffectRecord>, pub status: AgentStatus, pub resumable: bool, pub reload_failure: Option<ReloadConfigError>, pub creation_config: PersistedChildConfig, pub snapshot: tools::AgentSnapshotV2, pub created_at: String, pub updated_at: String, pub last_used_seq: u64 }`
  - `SubagentStore::{open(root_path), write_record_v2(&AgentRecordV2), read_record_v2(&str), list_meta_paths(), remove_record(&str), checked_transcript_path(path)}`
  - `SubagentBootV2::load(root_path: PathBuf, resolver: &dyn ChildConfigResolver) -> Result<Self, SubagentError>` (with `records: Vec<AgentRecordV2>`, `store: SubagentStore`)

- [ ] **Step 1: Write failing tests for V2 boot integrity, usage sidecar skipping & crash normalization**
  In `crates/shell/src/subagents/boot.rs` (`#[cfg(test)] mod tests`), add:
  ```rust
  #[tokio::test]
  async fn boot_rejects_v1_metadata_cycles_path_mismatch_and_symlinks_while_ignoring_chat_usage_sidecars() {
      let dir = tempfile::tempdir().unwrap();
      let root_path = dir.path().join("root-1.jsonl");
      std::fs::write(&root_path, "{\"schema_version\":4}\n").unwrap();
      let sub_dir = dir.path().join("subagents").join("root-1");
      std::fs::create_dir_all(&sub_dir).unwrap();

      // 1. Valid chat usage sidecar `<session_id>.jsonl.meta.json` MUST be skipped (not treated as corrupt agent meta).
      std::fs::write(sub_dir.join("0193a2b4-1234-7000-8000-000000000001.jsonl.meta.json"), "{\"schema_version\":2}").unwrap();
      let ok = SubagentBootV2::load(root_path.clone(), &NoopResolver).await.unwrap();
      assert!(ok.records.is_empty());

      // 2. V1 subagent metadata MUST fail explicitly with Persistence.
      std::fs::write(sub_dir.join("0193a2b4-1234-7000-8000-000000000001.meta.json"), "{\"version\":1}").unwrap();
      assert!(matches!(SubagentBootV2::load(root_path.clone(), &NoopResolver).await, Err(SubagentError::Persistence(_))));
      std::fs::remove_file(sub_dir.join("0193a2b4-1234-7000-8000-000000000001.meta.json")).unwrap();

      std::fs::write(sub_dir.join("malformed-id.meta.json"), "{}").unwrap();
      assert!(matches!(SubagentBootV2::load(root_path.clone(), &NoopResolver).await, Err(SubagentError::Persistence(_))));
      std::fs::remove_file(sub_dir.join("malformed-id.meta.json")).unwrap();

      // 3. Parent cycle (a -> b -> a) or path mismatch ("/root/wrong" under "/root" + "build") or duplicate path -> Err(Persistence).
      // Write two records forming a parent_session_id cycle and verify Err(SubagentError::Persistence(_)).
      // Write record with canonical_path = "/root/wrong", task_name = "build", parent = "root-1" and verify Err(Persistence).
      // On unix, place a symlink inside subagents/root-1/ and verify Err(Persistence).
  }

  #[tokio::test]
  async fn boot_marks_running_as_interrupted_and_keeps_interrupted_resumable() {
      // Fixture:
      // - PendingInit without transcript -> Interrupted, resumable = false
      // - Running with transcript -> Interrupted, resumable = true (or false + reload_failure if resolver fails, session_path kept)
      // - Completed / Errored / Interrupted -> keep resumable = true when resolver succeeds
      // - Shutdown -> stays Shutdown, resumable = false
  }
  ```

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell boot_rejects_v1 --offline`
  Expected: FAIL with missing `boot` module.

- [ ] **Step 3: Implement `AgentRecordV2` storage in `store.rs` and `SubagentBootV2` in `boot.rs`**
  - Implement Task 5’s recorder in the V2 store. Each turn effect includes originating turn and call IDs, operation kind and provisional/accepted state. Serialize updates with other writes for that session so a late terminal event cannot erase accepted marks. Reopen preserves these records without replaying operations.
  - In `crates/shell/src/subagents/store.rs`: add `AgentRecordV2` (`version = 2`, atomic `0o600` temp-write + `fsync` + `rename` + dir `fsync`), `write_record_v2`, `read_record_v2`, and `nofollow` symlink verification helper shared with transcript reading (`checked_transcript_path` checking `subagents/`, `subagents/<root>/`, and every relative component).
  - Persist `ForkRequestSurface` in a write-once private (`0o600`) sidecar file `subagents/<root>/<session_id>.fork_surface.json` (checked with `nofollow` and root confinement, referenced from metadata) rather than rewriting 60–100+ KiB inside `<session_id>.meta.json` on every status/sequence update. Preserve declaration order, schema content, `effective_system_prompt`, `inherited_environment_context`, and effective route/effort; store only model-visible prompt/env/declaration data, not headers, credentials, tool handles, or grants. An `all` record missing its required sidecar (including pre-amendment `all` records) or holding a corrupt sidecar yields `ReloadConfigError::MissingForkSurface` (`missing_fork_surface`) and becomes history-only with an explicit recovery reason; do not reconstruct it from a current role, current env, or generated prompt.
  - In `crates/shell/src/subagents/boot.rs`: implement `SubagentBootV2::load`: validate `subagents/<root>` with `symlink_metadata`, scan `store.list_meta_paths()` after checking entry type and symlinks. Recognize chat sidecars by the exact `<valid session ID>.jsonl.meta.json` layout. For every other `*.meta.json`, require a valid session ID stem and report `Persistence` on malformed names or unreadable records, validate every `<session_id>.meta.json` strictly requiring `version == 2` and matching `root_session_id` + `session_id`, verify `task_name` + `AgentPath::parse_absolute(&canonical_path)`, build parent graph verifying every node reaches `root_session_id` without cycles and matches `parent.canonical_path + "/" + task_name`, verify uniqueness of `canonical_path`, normalize crash states per Spec §5 & §7 (`Running -> Interrupted`, `PendingInit -> Interrupted`), validate `creation_config` with `resolver` for non-`Shutdown` nodes with transcripts (keeping `resident = false`), and persist normalized records atomically.

- [ ] **Step 4: Run boot & store tests & workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell boot_ --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/shell/src/subagents/store.rs crates/shell/src/subagents/boot.rs crates/shell/src/subagents/mod.rs
  git commit -m "feat(shell): add V2 tree metadata store and strict graph/crash recovery boot loader"
  ```

---

### Task 7: Shell Tree State Machine — Identity Index, `DeliveryTiming` Inbox, Dual-Cursor Activity Log, Idempotency & 2-Tier LRU Eviction

**Files:**
- Create: `crates/shell/src/subagents/inbox.rs`
- Create: `crates/shell/src/subagents/tree.rs`
- Modify: `crates/shell/src/subagents/mod.rs`

**Interfaces:**
- *Consumes:* `protocol::{AgentMessageDraft, AgentMessageKind, AgentTurnStatus}`, `tools::{AgentPath, AgentStatus, ToolScope, SubagentError}`, `super::store::AgentRecordV2`.
- *Produces:*
  - `inbox::DeliveryTiming::{Note, Steer, Queue}`
  - `inbox::AgentEnvelope { pub seq: u64, pub timing: DeliveryTiming, pub draft: AgentMessageDraft }`
  - `inbox::NodeInbox` (`enqueue(&mut self, draft: AgentMessageDraft, timing: DeliveryTiming) -> u64`, `pending_for_drain(&self, for_running_turn: bool, close_if_empty: bool) -> Vec<AgentEnvelope>`, `commit_delivered(&mut self, delivered_seqs: &[u64])`, `has_pending_followup(&self) -> bool`, `has_any_pending(&self) -> bool`, `pending_followup_count(&self) -> usize`)
  - `inbox::ActivityEvent { pub activity_seq: u64, pub inbox_seq: Option<u64>, pub message_id: Option<String>, pub sender_path: String, pub kind: AgentMessageKind, pub turn_id: Option<String>, pub summary: String }`
  - `inbox::NodeActivityLog` (`push(&mut self, ...)`, `peek_unobserved(&self) -> Vec<ActivityEvent>`, `commit_observed_up_to(&mut self, max_activity_seq: u64)`, `claim_new(&mut self) -> Vec<ActivityEvent>`, `mark_delivered_seen_for_messages(&mut self, delivered_message_ids: &[String])`, `has_unobserved(&self) -> bool`, `notify(&self) -> Arc<Notify>`)
  - `tree::{TreeNode, ResidentRuntime, PathEntry, TreeState, IdempotencyKey, CachedOpResult, EvictionCandidate, ResidencySlotGuard, PathReservationGuard, ExecutionPermit, TreeAdmissionFence, TeardownGuard}`
  - `TreeState` pure-state & RAII methods: `resolve_target(&self, caller_session_id: &str, raw_target: &str) -> Result<String, SubagentError>` (rejecting `PathEntry::ReservedPlaceholder` with `NotFound`), `has_running_direct_child(&self, parent_session_id: &str) -> bool` (`PendingInit | Running`), `reserve_path(...) -> Result<PathReservationGuard, SubagentError>`, `try_reserve_residency_slot(...) -> Option<ResidencySlotGuard>`, `acquire_execution_permit(&self) -> Result<ExecutionPermit, SubagentError>`, `pick_eviction_victim(&self, excluded_session_ids: &HashSet<String>, has_active_bash: &dyn Fn(&str) -> bool) -> Option<String>`, `record_turn_started(...)`, `record_turn_terminal(session_id, runtime_gen, turn_id, ...) -> TerminalDisposition`, `finish_turn_and_claim_next(...) -> Option<NextAgentTurn>`, `touch_lru(&mut self, session_id: &str)`, and `TeardownGuard` (wrapping `TaskTrackerToken` and recording `GuardAbandoned` on drop if not `.complete()`ed before releasing the token)

- [ ] **Step 1: Write failing unit tests for `DeliveryTiming`, 2-tier LRU eviction, stale generation guard, dual-cursor activity & idempotency**
  In `crates/shell/src/subagents/tree.rs` and `inbox.rs` (`#[cfg(test)] mod tests`), add:
  - `inbox_timing_holds_queue_until_turn_end_and_close_requires_steer_to_continue`:
    ```rust
    #[test]
    fn inbox_timing_holds_queue_until_turn_end_and_close_requires_steer_to_continue() {
        let mut inbox = NodeInbox::default();
        let s1 = inbox.enqueue(draft("m-note", AgentMessageKind::Message), DeliveryTiming::Note);
        let s2 = inbox.enqueue(draft("m-queue", AgentMessageKind::Followup), DeliveryTiming::Queue);
        let s3 = inbox.enqueue(draft("m-steer", AgentMessageKind::Followup), DeliveryTiming::Steer);

        // Steer keeps this turn open. Deliver all eligible items by acceptance sequence.
        let on_close: Vec<u64> = inbox.pending_for_drain(true, true).into_iter().map(|e| e.seq).collect();
        assert_eq!(on_close, vec![s1, s3]);

        // Mid-turn safe point (close_if_empty = false) drains Note + Steer in seq order, holding Queue.
        let mid_turn: Vec<u64> = inbox.pending_for_drain(true, false).into_iter().map(|e| e.seq).collect();
        assert_eq!(mid_turn, vec![s1, s3]);
        inbox.commit_delivered(&mid_turn);
        assert!(inbox.has_pending_followup()); // m-queue still pending!

        // Next idle turn drains m-queue.
        let next_turn: Vec<u64> = inbox.pending_for_drain(false, false).into_iter().map(|e| e.seq).collect();
        assert_eq!(next_turn, vec![s2]);
    }
    ```
  - `lru_eviction_prefers_zero_bash_idle_then_falls_back_to_bash_idle_and_respects_all_guards` (Review Focus #2):
    ```rust
    #[test]
    fn lru_eviction_prefers_zero_bash_idle_then_falls_back_to_bash_idle_and_respects_all_guards() {
        // Tree at cap 4 with /root + residents:
        // a (Running), b (Completed, pending_followup_count=1), c (Completed, active_bash=true, lru=1),
        // d (Interrupted, active_bash=false, lru=5), e (Completed, only Note/Message backlog, active_bash=false, lru=2),
        // f (Completed, active_bash=false, permission_waiting_count=1, lru=0),
        // g (Completed, active_bash=false, passed in excluded_session_ids, lru=0).
        // First pick -> e (0 bash beats c; note backlog does not block eviction; f & g excluded).
        // Mark e unloaded, second pick -> d; mark d unloaded, third pick -> c (fallback to bash-active idle);
        // fourth pick -> None (a=Running, b=has pending followup, f=awaiting_permission, g=excluded).
        // Verify list_agents touch_lru is NOT called and /root is never eligible.
    }
    ```
  - `late_terminal_delivers_once_without_releasing_new_turn`: hold turn A's terminal notification, start B on the same runtime, then release A twice. Assert one A body and activity, B still running with its execution slot, and no LRU eligibility. Repeat with a duplicate event from a retired runtime after reload. Track admitted turn ownership separately from the currently active turn.
  - `two_phase_path_reservation_raii_guards_and_admission_fence`:
    - While `/root/build` holds an uncommitted `PathReservationGuard` (`PathEntry::ReservedPlaceholder`), a second `reserve_path("/root/build")` returns `NameConflict`, whereas `resolve_target("/root", "build")` returns `NotFound` and `list_agents` omits it (no half-baked ghost in parallel batches).
    - Dropping `PathReservationGuard`, `ResidencySlotGuard`, or `ExecutionPermit` without `.commit()` automatically releases the placeholder/slot/permit; committing publishes `Committed(session_id)` for `resolve_target`.
    - `TreeAdmissionFence` (`tokio_util::task::TaskTracker`) double-checks `is_closed()` before and after token minting so `close()` + `wait().await` joins every admitted token cleanly.
  - `dual_cursor_wait_does_not_consume_inbox_body_or_spin` (Review Focus #4): claiming activity does not consume `NodeInbox` bodies. Enqueue a `queue`, then a `steer`; submit only the `steer` and assert the earlier `queue` activity remains observable. Check exact `message_id` matching independently of `notice_seq`, including a summary-only sibling event and unrelated notices. Submit the queued message later and confirm neither sampled message yields a duplicate activity.
  - Simulate two admissions with the same key in the pure tree state: one owner, one joining waiter and one receipt retained after runtime replacement.

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell inbox_timing_holds_queue --offline`
  Expected: FAIL with missing `tree` / `inbox` modules.

- [ ] **Step 3: Implement `inbox.rs` and `tree.rs` with strict invariant enforcement**
  - In `inbox.rs`, implement `DeliveryTiming` and `NodeInbox` with selective commits by exact `seq`; preserve held queue items and ordering across eviction, and pair `max_turns` + the `64 KiB` message cap with a bounded per-node inbox/activity memory guard (returning an explicit error on extreme burst overflow rather than OOM). In `NodeActivityLog`, record the exact sampled `message_id`s for inbox-backed events and remember out-of-order matches while an earlier item is held. Advance the activity cursor only over a contiguous prefix of observed events; never infer which messages were sampled from the largest sequence, conflate `inbox_seq` with `notice_seq`, or mark summary-only events from a sampling request. Provide `peek_unobserved` + `commit_observed_up_to` alongside `claim_new` so `wait_agent` can peek during the coalescing window, build the result first, drop subscriptions, and only then advance the cursor cleanly without losing photo-finish events or consuming inbox bodies. `TreeState::has_running_direct_child` inspects direct children of the caller in `PendingInit | Running`.
  - `tree.rs`: implement `TreeState` storing `nodes_by_session`, `path_to_session: HashMap<String, PathEntry>` (`ReservedPlaceholder | Committed(String)`), `runtimes_by_session` (each with `runtime_gen: u64`, `residency_gate: Arc<tokio::sync::RwLock<()>>`, `active_turn_id`, `permission_waiting_count: Arc<AtomicUsize>`, `stopping`, `stop_failed`, `stop_rx`). Implement RAII `PathReservationGuard`, `ResidencySlotGuard`, `ExecutionPermit`, `TreeAdmissionFence` (`tokio_util::task::TaskTracker` with Codex-style check-mint-recheck `admit_start()` -> `TaskTrackerToken`), and `TeardownGuard` (if dropped before `.complete()`, records `GuardAbandoned` with path/operation metadata into the shared cleanup failure state BEFORE dropping its `TaskTrackerToken`, so `admission_fence.wait().await` never misreports a crashed teardown as clean).
  - Maintain an operation table keyed by `(caller_session_id, tool_call_id)` for the life of the in-process tree. Atomically insert an in-flight entry before reserving a name/slot or enqueuing. Equivalent retries join its completion outside the tree mutex. Retain compact accepted receipts independently of actor residency or optional hot-cache eviction. Bind each key to its operation/argument fingerprint; reject inconsistent reuse. Complete waiters on every exit and allow a new attempt after confirmed rollback. Acceptance and publishing the receipt share a commit boundary independent of any waiting caller.
  - Track `last_used_seq`, `max_resident_subagents`, `reserved_slots`, `active_turn_count <= 1 + max_resident_subagents`, `next_runtime_gen`, and `AdmissionMode::{Open, Barrier, Closed}`; implement `finish_turn_and_claim_next` under the `TreeState` mutex to atomically record the finishing turn's terminal disposition and (when `AdmissionMode::Open && !stopping && allow_chain && inbox.has_pending_followup()`) mint Turn N+1's `turn_id` + hand off/acquire `ExecutionPermit` before returning `NextAgentTurn` (otherwise releasing the execution slot). All `pick_eviction_victim` checks reject `/root`, `excluded_session_ids`, `PendingInit`, `Running`, `permission_waiting_count.load(SeqCst) > 0`, `has_pending_followup()`, `in_flight_delivery_count > 0`, `stopping`, and `stop_failed`. Mutations run under short `std::sync::Mutex<TreeState>` (never held across `.await`).

- [ ] **Step 4: Run tree and inbox unit tests & workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell tree::tests --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell inbox::tests --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/shell/src/subagents/inbox.rs crates/shell/src/subagents/tree.rs crates/shell/src/subagents/mod.rs
  git commit -m "feat(shell): implement DeliveryTiming inbox, dual-cursor activity log, tree state machine, and 2-tier LRU eviction"
  ```

---

### Task 8: Shell Fork Builder & Child Session Factory — `fork.rs` & `factory.rs`

**Files:**
- Create: `crates/shell/src/subagents/fork.rs`
- Modify: `crates/shell/src/subagents/factory.rs`
- Modify: `crates/shell/src/subagents/mod.rs`

**Interfaces:**
- *Consumes:* `agent::{RoleCatalog, AgentCapabilities, render_v2_system_prompt, render_fork_boundary_message}`, `chat::ChatStateHandle::spawn_forked`, `tools::{AgentPath, ForkTurns, ToolScope, V2_AGENT_COORDINATION_TOOLS, SubagentError}`, `anchored::copy_nofollow`.
- *Produces:*
  - `fork::resolve_child_tool_scope(parent_execution_scope: &ToolScope, role: &AgentRole) -> ToolScope` resolves execution only. The captured request surface, not another scope, supplies the `all` declarations.
  - `fork::tighten_session_policy(saved: &SessionPolicy, live_root: &SessionPolicy) -> SessionPolicy`
  - `fork::resolve_child_route_and_effort(...) -> Result<(RouteSnapshot, Option<ThinkingLevel>), SubagentError>`
  - `fork::build_child_initial_items(...) -> Result<Vec<ConversationItem>, SubagentError>`
  - `fork::copy_inherited_images_nofollow(...) -> Result<(), SubagentError>`
  - `factory::ChildSessionFactory` allocating `(child_session_id, child_session_path)` via `chat::create_session_file(&sessions_dir)` first (under `PendingSpawnGuard`), building `initial_items` + copying images with that `child_session_id`, and passing `ChildSessionConfig.initial_items = Some(initial_items)` into V2 `start` / `load_child_chat` -> `ChatStateHandle::spawn_forked`, `ToolScope`, `AgentCapabilities`, `AgentInboxDrainer`, and `waiting_counter: Arc<AtomicUsize>`

- [ ] **Step 1: Write failing tests for fork context slicing, `ToolScope` intersection, `SystemReminder` boundary & config precedence**
  In `crates/shell/src/subagents/fork.rs` (`#[cfg(test)] mod tests`), add:
  - `fork_all_places_system_reminder_boundary_retains_unclosed_calls_strips_meta_route_prompt_index_and_copies_images`:
    ```rust
    #[tokio::test]
    async fn fork_all_places_system_reminder_boundary_retains_unclosed_calls_strips_meta_route_prompt_index_and_copies_images() {
        // Parent items: [System(parent_effective), User(parent_env), SessionMeta(...), Route(parent_route), User(idx=1, with image img1.png), Assistant("", [c_read, c_spawn])]
        // Parent is mid-turn (is_mid_turn = true). Build child initial items with ForkTurns::All:
        // Assert [0] is the exact parent effective system prompt, [1] is the verbatim parent env User,
        // ...inherited parent messages..., then TurnAborted("fork_boundary") immediately after [Assistant([c_read, c_spawn])],
        // and trailing SystemReminder(<fork_context> with execution restrictions) right before Followup (initial Followup is NOT baked in with hardcoded notice_seq = 1,
        // so subsequent ChatActor::append_agent_message assigns strictly monotonic high_water + 1).
        // Assert parent System, SessionMeta, and Route items are omitted; inherited User.prompt_index is cleared;
        // assert img1.png is copied to child.jsonl.images/ using copy_nofollow (and symlinked image fails with Err without fallback to empty).
    }
    ```
  - `role_tool_scope_strips_coordination_when_can_delegate_false_tightens_policy_and_enforces_model_effort_precedence`:
    - Verify the parent execution ceiling and the role intersect independently of the captured declarations. A delegating parent with `write_file` in its request but not in its executable scope cannot grant it to a role that permits writing. A non-delegating child has no executable coordination tools, though `all` can retain their declarations. `none` generates declarations from the final executable scope.
    - Verifies `ForkTurns::All` rejects an explicit `model` with `Err(InvalidArguments(_))`, ignores the role's `default_model` / `default_reasoning_effort`, and inherits the parent's model and effort (explicit `reasoning_effort` may still override); `ForkTurns::None` uses `explicit > role.default > parent`. When overriding `model` under `ForkTurns::None` to a non-reasoning or different-effort route while **omitting** `reasoning_effort`, resolves cleanly via target route default / clamped effort instead of falsely rejecting against the parent's `High` effort, whereas an **explicitly** unsupported `reasoning_effort` returns `Err(InvalidArguments(_))`.
    - Verifies `tighten_session_policy(saved, live_root)` enforces `bash_enforcement == BashEnforcement::RequireSandbox` when either sets `RequireSandbox`, `sandbox_available = saved && live_root`, `enforce_workspace_boundary |= live_root`, intersects `writable_roots`, and merges ONLY `RuleAction::Deny` / `RuleAction::Ask` rules from `live_root` while verifying a looser `live_root` `RuleAction::Allow` rule never loosens `saved`.

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell fork_all_places_system_reminder --offline`
  Expected: FAIL with missing `fork` module.

- [ ] **Step 3: Implement `fork.rs` and update `factory.rs`**
  - Create `crates/shell/src/subagents/fork.rs`:
    - Validate `agent_type` against `RoleCatalog` (`InvalidArguments` if unknown) and compute `effective_fork_turns = explicit_fork_turns.or(role.fork_turns).unwrap_or(ForkTurns::All)`. Do NOT impose any depth cap.
    - Intersect the parent's **execution** scope with the role's full tool scope (`allowed_tools` + `disallowed_tools`, where `allowed_tools == None` adds no allowlist restriction), and unconditionally strip all root-only / interactive-only tools (currently `ask_user`, e.g. `.without_tool("ask_user")`) from execution while keeping them in `all` declarations for prompt-cache parity. Apply inherited and role delegation restrictions (`without_coordination()` when delegation is disabled), the tree delegation policy, and inherited and role background Bash restrictions. Background requires executable Bash and both ceilings to allow transfer; otherwise remove task tools from execution and deny background arguments and transfer. For `all`, if the child is allowed any deferred tool absent from inherited `ordered_tool_specs` (including parent budget-demoted tools) and parent allowed the bridge, retain `tool_search` and `tool_call` in execution. Save the resulting execution ceiling and `role.output`. For `all`, take the visible surface verbatim from `ForkSnapshot` (`ForkRequestSurface`); never intersect or regenerate its declarations.
    - Enforce `prompt_mode` by effective `fork_turns`: when `effective_fork_turns == ForkTurns::All`, force `child_definition.prompt_mode = PromptMode::Extend` and `custom_system_prompt = None` regardless of `role.prompt_mode`; when `ForkTurns::None`, apply `PromptMode::Full` (`custom_system_prompt = Some(role.instructions)`) or `Extend`.
    - Implement `tighten_session_policy(saved, live_root)` delegating to `saved.tighten_with(live_root)` so reload always enforces the stricter intersection of saved and current tree security policies without loosening creation-time `Allow`/`Ask`/`Deny` ceilings.
    - Resolve model/reasoning effort per Spec §2.1 & §2.2 (`ForkTurns::All`: ANY explicit `model` — including `"inherit"` or blank — is rejected with `InvalidArguments`, role `instructions` / `prompt_mode` / `default_model` / `default_reasoning_effort` are ignored while `role.max_turns` narrowing still applies, parent model and effort are inherited, explicit supported `reasoning_effort` may override; `ForkTurns::None`: explicit > role default > parent; validate model exists and effort is valid for route BEFORE reservation; map 7-level `thinking-level` via `clamp_thinking_level` / provider-effort rules, e.g. `medium` -> `high` on a `low`/`high`-only route). When caller explicitly switches `model` under `ForkTurns::None` and **omits** `reasoning_effort`, fall back to the target route's default / `protocol::clamp_thinking_level` (or `None` when `!route.reasoning`) rather than rejecting parent effort incompatibility; reject only when caller explicitly requests an unsupported `(model, reasoning_effort)` combination.
    - For `all`, embed the runtime-authored statement of executable tools, `ask_user` unavailability, delegation restrictions, foreground-only Bash restrictions, and any `role.output` JSON schema inside `<fork_context ...>` (permanently preserved by `compact.rs`), and keep the initial `Followup` to the exact user-assigned task. Do not add child role duties to the inherited system prompt or `<fork_context>`.
    - Build `none` history as `[System(generated_child_prompt), User(child_env)]`. Build `all` as `[System(inherited_effective_prompt), User(parent_env_verbatim), ...filtered_parent_prefix..., (TurnAborted("fork_boundary") if mid-turn), SystemReminder(<fork_context>)]` (rendering fallback env only if parent had none). Omit parent `System`, `SessionMeta`, and `Route` items; clear inherited `User.prompt_index` while preserving parent's `<environment_context>` verbatim. Preserve summaries, attributed messages and unclosed tools, and initialize the child's cumulative token usage ledger strictly at `0` (never charging inherited history or parent compaction usage to the child). Copy images via `copy_nofollow` (after confirming parent transcript/images are flushed), propagating errors rather than falling back to empty history. Append `Followup` through `ChatActor` at `high_water + 1`.
    - Run deterministic preflight (no model sampling) against the same system prompt (passing empty `extension_context` for `all`), verbatim env, ordered declarations, route/effort and complete initial task that will be submitted. Apply tool-result repair and model image filtering; dry-run adapter encoding and price the minimum non-compactable skeleton plus those declarations against the context window. If the skeleton cannot fit, roll back staged files and reservations. If only the full history exceeds the budget, use the existing first-sampling compaction path without dropping the inherited prompt, declarations, `<fork_context>`, or task anchor.
  - Update `crates/shell/src/subagents/factory.rs` to implement the exact V2 session-file allocation & `spawn_forked` handoff order:
    1. Allocate `(child_session_id, child_session_path) = chat::create_session_file(&self.sessions_dir)?` **first** and immediately register `<child_session_id>.jsonl`, `<child_session_id>.jsonl.images/`, and any `<child_session_id>.fork_surface.json` on `PendingSpawnGuard` (so any mid-preflight or mid-spawn failure or dropped Future unlinks all of them deterministically);
    2. Use that `child_session_id` and `child_session_path` when calling `fork::build_child_initial_items` (so `render_fork_boundary_message(agent_path, &child_session_id, role_name, initial_task)` embeds the real session ID) and `fork::copy_inherited_images_nofollow(..., &child_images_dir, ...)`, preserve `factory.rs` `user_authored_text` backfill from the parent's `ClientContentStore` for Auto-mode classifier inspection, run deterministic preflight validation, and for `all` atomically persist `<child_session_id>.fork_surface.json` (`temp + 0o600 + fsync + rename`, `nofollow` verified, capturing the parent's post-`effort_auto` / `stamp_reasoning` `effective_thinking_level`) BEFORE returning/disarming `PendingSpawnGuard`;
    3. Pass staged `initial_items` and the saved request surface through `start` to the shared Task 11 `load_child_chat` path, forwarding `small_model`, `aux_llm_client`, `aux_sampling_access`, `tandrio_home`, and `protected_skill_roots` while keeping child `auto_title_enabled = false` and `effort_auto = false`, and verifying initial transcript + `fork_surface` sidecar durability prior to `spawn_agent` commit. Build the executable bridge and permissions independently. Use the same surface for preflight, request assembly after compaction, and later sampling, including after MCP/skill refresh. Any current executable registration removed by a refresh is rejected on call, even if its inherited declaration remains visible.

- [ ] **Step 4: Run fork tests & workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell subagents::fork::tests --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/shell/src/subagents/fork.rs crates/shell/src/subagents/factory.rs crates/shell/src/subagents/mod.rs
  git commit -m "feat(shell): add V2 fork context builder, nofollow image copy, and child session factory"
  ```

---

### Task 9: Shell Tree Coordinator Core — Spawn Reservation/Rollback, 3-Mode Delivery, Idle Persistence, `TurnResult` Routing & `wait_agent`

**Files:**
- Modify: `crates/shell/src/subagents/manager.rs` (begin modular V2 `AgentTreeManager` alongside temporary V1 shims until Task 12)
- Modify: `crates/shell/src/subagents/manager_tests.rs`
- Modify: `crates/shell/src/subagents/mod.rs`

**Interfaces:**
- *Consumes:* `TreeState`, `NodeInbox`, `NodeActivityLog`, `SubagentBootV2`, `ChildSessionFactory`, `SessionHub::parent_input` (`Arc<ParentInputWatch>`), `fork::*`, `PathReservationGuard`, `ResidencySlotGuard`, `ExecutionPermit`, `TreeAdmissionFence`. Tests in this task call manager methods with an explicit caller identity.
- *Produces:*
  - `AgentTreeManager::{new, spawn_agent, send_agent_message, wait_agent, route_turn_terminal, record_root_status, on_host_shutdown_flush}`
  - `PendingSpawnGuard` (RAII `Drop` spawning detached `tokio::spawn` holding `TaskTrackerToken` to stop provisional child actors & remove uncommitted disk artifacts if the spawn future is cancelled mid-await)
  - Per-node `tokio::sync::Mutex<()>` serialization for reload/evict/terminate + `OwnedRwLockReadGuard` (`residency_gate`) pinning for send/reload so `std::sync::Mutex<TreeState>` is NEVER held across `.await`

- [ ] **Step 1: Write failing coordinator core tests covering races, idle persistence, eviction+grandchild `TurnResult`, `wait_agent` & `ParentInputWatch`**
  In `crates/shell/src/subagents/manager_tests.rs`, write tests:
  - `concurrent_same_parent_duplicate_task_name_allows_at_most_one_and_hides_uncommitted_placeholder`:
    ```rust
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_same_parent_duplicate_task_name_allows_at_most_one_and_hides_uncommitted_placeholder() {
        // Harness: AgentTreeManager with cap 4, gate paused before factory return on first spawn.
        // Call manager.spawn_agent concurrently for "build" from the same root turn with distinct call IDs,
        // and concurrently call send_agent_message("/root/build", Note) before first spawn commits:
        // Assert: second spawn returns Err(SubagentError::NameConflict(_)), premature send returns Err(SubagentError::NotFound),
        // and after gate releases first spawn returns Ok(AgentSpawnResult { task_name: "/root/build" }) with active resident count == 1.
        // Repeat with first spawn Future dropped at gate: PendingSpawnGuard detaches cleanup, stops child, removes disk meta/jsonl, and releases slot & placeholder.
    }
    ```
  - `retry_joins_inflight_and_recovers_accepted_receipt`: for both spawn and send, overlap two attempts with the same caller and call ID at the admission barrier, drop the first reply, then retry again after heavy unrelated traffic and actor eviction. All observers get the original path/message ID, with one node/inbox entry and one taint. Distinct call IDs still contend normally for a name.
  - `fork_all_explicit_model_rejected_without_reservation_or_eviction`: fill the resident pool, leave an eligible idle victim with a live background job, and submit `fork_turns=all` plus an explicit `model`. Assert `invalid_arguments`, no name or capacity reservation, no victim teardown or Bash stop, and successful reuse of the proposed name with valid arguments.
  - `concurrent_reload_double_check_dead_actor_cleanup_and_note_resumable_validation`:
    - Two concurrent `send_agent_message("steer")` calls on an evicted `/root/build` contend on per-node `reload_lock`; assert the second acquires `residency_gate` read pin after reload completes without double-loading and drops its extra `ResidencySlotGuard`.
    - Sending `mode="note"` to an unloaded `Shutdown` or `resumable == false` node fails immediately with `NotResumable(_)` (never enqueuing into a dead node's inbox).
    - Force-closing a child actor channel causes the next command observing `session actor closed` to release its slot, mark `Errored`, and persist `AgentRecordV2`.
  - `evicting_idle_parent_allows_running_grandchild_to_deliver_result_and_idle_parent_persists_turn_result`: (Review Focus #2 & #4)
    - Fill cap 4 with `/root/build` (idle) -> `/root/build/recovery` (blocked on barrier) -> `/root/a`, `/root/b`; spawn `/root/c` which evicts idle `/root/build`; release `/root/build/recovery` so its turn ends and enqueues `TurnResult` into `/root/build`'s inbox; reload `/root/build` via `send_agent_message("queue")` and assert `/root/build`'s next sampling request sees grandchild's `TurnResult` before the new queued message.
    - Separately verify when `/root` IS resident & idle and `/root/build` finishes a turn, `/root` calls `DrainAgentInbox { wake_if_idle: false }`, writing `/root/build`'s `TurnResult` directly to `/root`'s JSONL without starting a `/root` model turn (surviving clean exit + reopen!), AND verify once `/root`'s next prompt actually calls `submit_with_token_estimate` with that persisted `TurnResult` (even alongside higher-`notice_seq` `BackgroundTaskNotice`s or inherited parent history), `AgentInboxDrainer::on_sampling_submitted(&message_ids)` calls `mark_delivered_seen_for_messages` to advance past `/root/build`'s `inbox_seq` so a subsequent `wait_agent` blocks cleanly for `/root/review` instead of returning stale `/root/build` activity or swallowing `/root/review`!
  - `wait_agent_subscribes_before_check_honors_parent_input_without_consuming_cursor_and_enforces_root_note_only`:
    - `send_agent_message("/root", "steer" | "queue")` returns `Err(SubagentError::InvalidArguments(_))`.
    - `send_agent_message("/root", "note")` succeeds (`AgentSendResult`), leaves `/root` idle, and wakes `wait_agent` on `/root` without consuming body.
    - Setting `parent_input.mark_pending()` on `/root` wakes `wait_agent` with `timed_out: false` AND `"Wait interrupted by new input."` **without** advancing `NodeActivityLog` cursor (subsequent `wait_agent` still observes any queued mail activity), whereas a child calling `wait_agent` does NOT trigger early return from `/root`'s `ParentInputWatch`, and completing a background Bash task (in either a child session or the caller's own session) does NOT mark `ParentInputWatch` or `NodeActivityLog` and does NOT wake `wait_agent`.
    - Photo-finish & `1_500 ms` coalescing window (using `tokio::time::pause()` / controllable clock):
      - When `/root` has two running direct children `/root/a` and `/root/b` and `wait_agent` is blocking, `/root/a` finishing opens a `1_500 ms` coalescing window (bounded by remaining `timeout_ms`) instead of returning immediately; `/root/b` finishing at `+400 ms` closes the window early (no remaining running direct children) and merges both terminals into one summary while keeping `/root/a` and `/root/b` `TurnResult` bodies persisted individually once. If `/root/c` is still running, the window expires at `+1_500 ms` and reports `/root/a` + `/root/b`.
      - If `/root` receives a non-terminal agent message (`note`) or `/root` user input during the `1_500 ms` window, `wait_agent` exits early: incoming message merges into the activity summary and advances cursor only to the snapshot boundary built before unsubscribe; `/root` user input returns `"Wait interrupted by new input."` (`timed_out: false`) and leaves `NodeActivityLog` cursor untouched (so the triggering `/root/a` terminal remains observable on the next `wait_agent`).
      - Symmetric photo-finish: when `ParentInputWatch`, agent message, and child terminal arrive nearly simultaneously, whichever branch wins leaves the losing side intact for the next delivery (user-input win leaves activity cursor untouched; activity win leaves `ParentInputWatch` pending).

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell concurrent_same_parent_duplicate_task_name --offline`
  Expected: FAIL with missing `AgentTreeManager` methods.

- [ ] **Step 3: Implement `AgentTreeManager` spawn, delivery, idle persistence, `TurnResult` routing & `wait_agent`**
  - Route model spawn and send through Task 7’s `TreeAdmissionFence` (`admit_start()`) + operation table before any side effect.
  - Resolve `role` from `agent_type` (`InvalidArguments` if unknown), compute `effective_fork_turns = explicit_fork_turns.or(role.fork_turns).unwrap_or(ForkTurns::All)`, and reject effective `all` + any explicit `model` (including `"inherit"` or blank) plus invalid route/effort BEFORE `op_guard` idempotency registration and before reserving a path, resident slot, or execution permit and before any eviction. Capture the parent's `ForkSnapshot`, execution ceiling, and inherited images BEFORE reserving a residency slot (which may evict an idle node), and pass `caller_session_id` in `excluded_session_ids` when reserving/evicting. Then reserve name and slots, build and preflight the staged fork, atomically persist any `all` `.fork_surface.json` sidecar + initial transcript, and start the provisional actor under `PendingSpawnGuard`. Deliver its initial `Followup` through `NodeInbox` / `DrainAgentInbox` and `append_agent_message`. Commit reservations and disarm rollback only after durable persistence and acceptance; on init failure/rollback notify the direct parent's `activity_log.notify()` so any coalescing `wait_agent` exits early; use the operation table to resolve a lost receipt before rolling back. Dropped or failed pre-accept work stops the provisional actor and cleans staged artifacts under `TeardownGuard`; an accepted actor runs independently of the caller.
  - Implement 3-mode `send_agent_message`:
    - Hold `OwnedRwLockReadGuard` (`pin_residency()`) on loaded resident runtimes for the full delivery (including `DrainAgentInbox { wake_if_idle: false }`), preventing concurrent eviction until submission completes. After `residency_gate.read_owned().await` returns, re-verify under `TreeState` that the loaded runtime's `runtime_gen == captured_gen` (Codex `pin_v2_residency` rule): on mismatch (concurrent eviction finished while awaiting the read lock), retry — `Steer`/`Queue` fall through to reload, and `Note` falls through cleanly to the unloaded inbox path within the same `TreeState` lock without spuriously failing.
    - When reloading an unloaded node, pass both `{caller_session_id, target_session_id}` in `excluded_session_ids`, acquire `reload_lock`, AND **double-check** if another concurrent caller already loaded it (if loaded, pin its runtime and drop the redundant `ResidencySlotGuard` without double-reloading).
    - Apply Task 7’s eligibility and sequence rules at each safe point. Idle wake drains all pending envelopes in acceptance order before sampling.
    - Target `"/root"` rejects `Steer`/`Queue` with `InvalidArguments`; allows `Note` (enqueues `AgentMessageKind::Message` with `DeliveryTiming::Note`, posts activity, calls `DrainAgentInbox { wake_if_idle: false }` if `/root` is idle so it persists cleanly without waking).
    - Non-root targets: **before** enqueuing in ANY mode (including `Note` on unloaded/cold-restored nodes), verify `node.status != AgentStatus::Shutdown && node.resumable` (returning `NotResumable(reason)` / `ShuttingDown` — never enqueuing into dead nodes); `Note` enqueues with `DeliveryTiming::Note` (reconstructing lazy in-memory `NodeInbox` after reopen via `resolve_target` + record lookup without loading actor); `Steer` enqueues `DeliveryTiming::Steer` (acquiring `ExecutionPermit` when waking idle, reloading if unloaded) and calls `DrainAgentInbox(wake_if_idle: true)`; `Queue` enqueues `DeliveryTiming::Queue` (if idle acquires `ExecutionPermit` and wakes immediately; if running stays buffered until actor finishes current turn and atomically claims `NextAgentTurn`).
    - Cross-tree / bare non-path IDs / uncommitted `ReservedPlaceholder` -> `NotFound`.
    - When sending to a supposedly resident child actor returns `session actor closed` (unexpected crash), immediately purge the dead runtime, release its residency slot, transition node to `Errored`, notify the direct parent's `activity_log.notify()` (for any coalescing `wait_agent`), and persist `AgentRecordV2`.
  - Initialize `/root` in `TreeState` as `AgentStatus::Completed` (resident and ready), and standardize `TurnOutcome -> AgentStatus`: `Completed | Empty => Completed`, `Cancelled => Interrupted`, `Error | MaxTurnsReached | StationarityEnded => Errored`.
  - Implement `AgentInboxDrainer::on_turn_finished_and_claim_next` in `AgentTreeManager` as the lossless direct terminal callback (NEVER relying solely on the bounded broadcast `SessionEvent` channel which can lag under burst load): keep each admitted turn's originating `runtime_gen` and initiator; use `(child_session_id, turn_id)` to dispatch `route_turn_terminal` once even when a later turn has started; under one `TreeState` lock check `AdmissionMode::Open && !stopping && allow_chain && inbox.has_pending_followup()`, atomically transition `(runtime_gen, active_turn_id)` + `ExecutionPermit` to `NextAgentTurn` (so there is never an idle gap where LRU eviction or a concurrent slot steal can corrupt active state), or release the slot when going idle.
  - Deliver the UTF-8-bounded 8 KiB body to the direct parent and post summary-only activity for an initiating sibling. Deduplicate both on retry. When a child's turn finishes normally (`Completed`) and its saved config has `output: Some(schema)`, run `agent::validate_role_output_json(&schema, final_text)` without re-prompting/yielding: on mismatch, record the turn terminal as `AgentStatus::Errored` (`AgentTurnStatus::Errored`) and format the bounded `TurnResult` (`<= 8 KiB` UTF-8) to preserve BOTH the format error explanation AND the raw output text (truncating only raw text if needed so the error explanation is never dropped). Drain an idle resident parent's transcript via `DrainAgentInbox { wake_if_idle: false }` (while holding its `residency_gate` read pin, strict no-op inside active turns/compact/rewind/delete). Record the reason on the sender if the parent cannot accept the result. Implement `AgentInboxDrainer::on_sampling_submitted(&self, message_ids: &[String])` on `AgentTreeManager` to acquire the short `TreeState` lock and call the current session's `activity_log.mark_delivered_seen_for_messages(message_ids)` whenever `turn.rs:762` submits a real sampling request, ensuring already-read `TurnResult`s or notes advance past their in-process `inbox_seq` without conflating `ChatActor` `notice_seq` or causing phantom wakeups on future `wait_agent` calls.
  - Implement retry-loop capacity eviction (`loop { if let Some(slot) = try_reserve() { return Ok(slot); } if !try_evict_one_resident().await? { return Err(CapacityExceeded); } }`), using non-blocking `residency_gate.try_write_owned()` to skip busy pinned runtimes and running confirmed victim shutdown + inbox transfer + runtime removal in a **detached `tokio::spawn`** wrapped in `TeardownGuard` (so panic/abort records `GuardAbandoned` before releasing `TaskTrackerToken`, and caller cancellation never abandons half-stopped victims).
  - Implement `wait_agent`: subscribe to `NodeActivityLog.notify()` (and `ParentInputWatch` when `caller_session_id == root_session_id`) BEFORE checking `peek_unobserved()` backlog (if backlog exists before blocking, return immediately without entering the coalescing window); do NOT subscribe to any `TaskRegistry` or `SessionTaskCoordinator` completion events (neither child-session nor caller-own background Bash completions wake `wait_agent`). When `wait_agent` wakes while blocking, enter a `1_500 ms` coalescing window (capped by remaining overall `timeout_ms`) ONLY when newly arrived unobserved events consist solely of direct-child `TurnResult`(s), no `ParentInputWatch` is pending on `/root`, `TreeState::has_running_direct_child(caller_session_id)` is `true`, and remaining `timeout_ms > 0`; stay in the window until either the coalescing deadline elapses, remaining overall `timeout_ms` expires (once inside the coalescing window, exiting due to either `1_500 ms` expiry OR remaining overall `timeout_ms` cap STILL returns `timed_out: false` with the activity summary and commits the cursor; `timed_out: true` is returned ONLY on zero-activity waits), all direct children leave `PendingInit | Running` (`!has_running_direct_child`, including rollback/`terminate_agent`/crash waking parent `activity_log.notify()`), a non-terminal agent message arrives in `peek_unobserved()`, `ParentInputWatch` fires on `/root`, or cancellation occurs. Coalescing merges **only the summary** (never message or `TurnResult` bodies). For commit ordering on photo-finish: when returning observed activity, snapshot via `peek_unobserved()` and construct the summary result **first**, drop/unsubscribe listeners **second**, and only then call `commit_observed_up_to(max_activity_seq)` for the exact reported events; when `ParentInputWatch` wins on `/root` (either initially or during coalescing), return `"Wait interrupted by new input."` (`timed_out: false`) **without** advancing `NodeActivityLog` cursor (and leave cursor untouched on cancellation or zero-activity timeout). Enforce `WaitBounds`; whichever side wins a photo-finish, the losing side remains pending for the next delivery; never consume inbox bodies.

- [ ] **Step 4: Run coordinator core tests & workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell concurrent_same_parent_duplicate_task_name --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell retry_joins_inflight --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell concurrent_reload_double_check --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell fork_all_explicit_model_rejected_without_reservation_or_eviction --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell evicting_idle_parent_allows_running_grandchild --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell wait_agent_subscribes_before_check --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/shell/src/subagents/manager.rs crates/shell/src/subagents/manager_tests.rs crates/shell/src/subagents/mod.rs
  git commit -m "feat(shell): implement AgentTreeManager spawn, 3-mode delivery, idle TurnResult persistence, and wait_agent"
  ```

---

### Task 10: Shell Coordinator Control & Eviction — `control_view.rs`, `interrupt_agent`, `list_agents`, `terminate_agent`, `list_tree_tasks`, Eviction & Schema v4 Reader

**Files:**
- Create: `crates/shell/src/subagents/control_view.rs`
- Modify: `crates/shell/src/subagents/control_slot.rs` (update `SubagentControlSlot` -> `AgentControlSlot`)
- Modify: `crates/shell/src/subagents/manager.rs`
- Modify: `crates/shell/src/subagents/manager_tests.rs`
- Modify: `crates/shell/src/subagents/mod.rs`

**Interfaces:**
- *Consumes:* `AgentTreeManager`, `TreeState`, `tools::{AgentControl, TaskRecordSnapshot}`.
- *Produces:*
  - `control_view::AgentControlView` (implements `tools::AgentControl` bound to session identity and the taint recorder, forwarding per-call `(caller_turn_id, caller_call_id)` from `ToolContext` to `AgentTreeManager`)
  - `AgentTreeManager::{interrupt_agent, list_agents, terminate_agent, snapshots, read_transcript, list_tree_tasks, read_tree_task_log_page, kill_tree_task, evict_lru_victim}`
  - Replace hardcoded `const TRANSCRIPT_SCHEMA_VERSION: u32 = 3;` (`manager.rs:3152`) with `chat::JSONL_SCHEMA_VERSION` (`4`).

- [ ] **Step 1: Write failing control, eviction, `terminate_agent` & schema v4 transcript read tests**
  In `crates/shell/src/subagents/manager_tests.rs`, add:
  - `interrupt_list_root_prefix_and_terminate_agent_lifecycle`:
    ```rust
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interrupt_list_root_prefix_and_terminate_agent_lifecycle() {
        // 1. /root/build runs child /root/build/recovery; /root runs sibling /root/builder.
        //    list_agents(path_prefix=None) includes "/root" (with live Running/Completed status) and all resident descendants in sorted canonical path order.
        //    Calling list_agents(path_prefix=Some("recovery")) FROM "/root/build" resolves relative prefix -> "/root/build/recovery".
        //    list_agents(path_prefix=Some("build")) from "/root" matches "/root/build" and "/root/build/recovery", NOT "/root/builder".
        // 2. Child /root/build/recovery interrupting itself or "/root" returns Err(SubagentError::InvalidArguments(_));
        //    /root/builder interrupting sibling "/root/build/recovery" succeeds and preserves /root/build/recovery's background Bash tasks!
        //    Interrupting an unloaded/idle node returns previous_status idempotently WITHOUT loading actor.
        // 3. host calls terminate_agent("/root/build") -> post-order shuts down /root/build/recovery then /root/build,
        //    marks both AgentStatus::Shutdown (resumable = false), and send_agent_message("/root/build/recovery", "queue" | "note")
        //    fails with Err(SubagentError::NotResumable(_)) without creating a new agent of that name.
        // 4. read_transcript succeeds on Schema v4 JSONL containing AgentMessage + TurnAborted, and list_tree_tasks populates owner_agent_path.
    }
    ```
  - `cancelled_eviction_completes_victim_teardown_and_rejects_late_mail`:
    - Fill cap so `/root/build` (idle) must be evicted for `/root/replacement`; hold `/root/build`'s shutdown hook; cancel `/root`'s spawn call mid-eviction while concurrently dispatching `send_agent_message("/root/build", "note")` and retrying across a multi-candidate retry loop (`busy` pinned node skipped in favor of next candidate).
    - Release shutdown hook: assert `/root/build` finishes teardown cleanly inside detached `tokio::spawn`, late mail behind shutdown does NOT land on a closed runtime, and subsequent `spawn_agent("replacement")` succeeds cleanly without capacity leak.

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell interrupt_list_root_prefix --offline`
  Expected: FAIL with missing `AgentControlView` / `terminate_agent`.

- [ ] **Step 3: Implement `control_view.rs`, `AgentControlSlot`, control operations & eviction**
  - Create `crates/shell/src/subagents/control_view.rs`: implement `root_control` and `child_control_for` here and implement `tools::AgentControl` forwarding `(caller_session_id, caller_path, caller_turn_id, caller_call_id)` supplied from `ToolContext` (`turn_id`, `call_id`) to `AgentTreeManager`, and using Task 5's caller-bound side-effect record at admission and finalizing it only on accepted mutating operations (never on rejected spawn/send, `list_agents`, `wait_agent`, or no-op `interrupt_agent`).
  - Implement in `AgentTreeManager`:
    - `interrupt_agent`: reject `/root` and self (`caller_session_id == target_session_id`) with `InvalidArguments`; allow interrupting any other non-root same-tree node (including siblings/ancestors); idempotent on idle/evicted nodes without loading them.
    - `list_agents`: resolve `path_prefix` via `caller_path.resolve(prefix)` (supporting relative paths such as `"recovery"` from `/root/build`, mapping `PathError` -> `InvalidArguments`); list resident nodes (`"/root"` + resident descendants, omitting uncommitted `ReservedPlaceholder` entries) in stable canonical path order without bumping LRU; return `ResultTooLarge` if JSON exceeds 16 KiB.
    - `terminate_agent(target_path)`: post-order recursively shut down target + descendants, stop their Bash tasks, mark each `AgentStatus::Shutdown`, `resumable = false`, persist `AgentRecordV2`, return `TreeCleanupReport`.
    - `list_tree_tasks` / `read_tree_task_log_page` / `kill_tree_task`: aggregate tasks across `/root` + all child registries/sidecars, setting `owner_agent_path = Some(canonical_path)` and `owner_session_id = Some(session_id)`, routing log page reads & kills strictly to the owning session.
    - Extend the Task 9 retry-eviction (`evict_lru_victim`) tests for host control operations: pass `excluded_session_ids` (including caller + target ancestors/dependencies) into `TreeState::pick_eviction_victim`, check non-blocking `residency_gate.try_write_owned()` (skipping pinned `Busy` candidates and retrying next LRU candidate in `loop { try_reserve; else try_evict_one_resident; }`), and once write lock is acquired execute victim `handle.shutdown_with_report().await` + Bash stop + inbox preservation + runtime removal inside a **detached `tokio::spawn`** holding `TaskTrackerToken` (so cancelling the caller never aborts half-stopped victims); retain failed stops (`stop_failed`) for Task 11 recovery.
    - `read_transcript`: validate `nofollow` paths and accept JSONL headers up to `chat::JSONL_SCHEMA_VERSION` (`4`), replacing old `const TRANSCRIPT_SCHEMA_VERSION: u32 = 3;`.

- [ ] **Step 4: Run coordinator control tests & workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell interrupt_list_root_prefix --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell cancelled_eviction_completes_victim --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/shell/src/subagents
  git commit -m "feat(shell): add AgentControlView, terminate_agent, live /root listing, tree tasks, eviction, and v4 transcript read"
  ```

---

### Task 11: Shell Host Wiring — Live `/root` Status, `JoinSet` Post-Order Tree Shutdown, Root Delete Gate & Active-Only Rewind Integration

**Files:**
- Modify: `crates/shell/src/host.rs`
- Modify: `crates/shell/src/lib.rs`
- Modify: `crates/shell/src/session/{actor,handle,rewind_cmd,rewind_state}.rs`
- Modify: `crates/shell/src/subagents/manager.rs` (`shutdown_descendants`, active-only `has_open_agents`, taint hooks)
- Modify: `crates/shell/src/subagents/manager_tests.rs`

**Interfaces:**
- *Consumes:* `AgentTreeManager`, `AgentControlView`, `SubagentBootV2`, `AgentControlSlot`, `ToolBridge::with_tool_scope`, `AgentBuilder::with_capabilities`, `tokio::task::JoinSet`, `tools::SessionPolicy::tighten_with`.
- *Produces:*
  - `SessionWiring::{max_resident_subagents, wait_bounds, role_catalog, with_max_resident_subagents, with_wait_bounds, with_role_catalog}`
  - `AgentTreeManager::has_open_agents(&self) -> bool` (true ONLY when at least one non-root node is `PendingInit`, `Running`, has undelivered `Followup`, or holds an active spawn reservation — NOT merely idle resident `Completed`/`Errored`/`Interrupted`)
  - `AgentTreeManager::shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError>` (post-order descendant shutdown using `tokio::task::JoinSet`, parallel sibling subtrees, awaits `TreeAdmissionFence`, per-path error aggregation)
  - Actor-independent `TreeCleanupCoordinator` (shared by `SessionHandle` and `AgentTreeManager` to orchestrate single-flight non-reentrant descendant shutdown + root local `ConfirmShutdownWithReport` + delete ordering, retry-safe across actor exit and caller timeouts)
  - `SessionHandle::{shutdown_subagents, shutdown_tree_with_report, shutdown_with_report, delete, terminate_agent, agent_snapshots, list_tree_tasks, read_tree_task_log_page, kill_tree_task}`

- [ ] **Step 1: Write failing tests for `JoinSet` post-order shutdown, delete gate, rewind taint & idle-resident `/rewind` non-blocking**
  In `crates/shell/src/subagents/manager_tests.rs`, add:
  - `post_order_tree_shutdown_stops_grandchildren_before_children_and_reports_partial_failure_for_retry` (Review Focus #5):
    ```rust
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn post_order_tree_shutdown_stops_grandchildren_before_children_and_reports_partial_failure_for_retry() {
        // 3-level tree: /root/a/leaf1, /root/a, /root/b/leaf2, /root/b.
        // Begin via root.delete() with a running grandchild and an in-flight spawn.
        // Verify admissions freeze first, each descendant stops before its ancestor, and root cleanup runs last.
        // Independently inject a root failure and a leaf failure, then both together. All siblings are attempted.
        // Assert every unconfirmed path is reported and no session artifacts are deleted.
        // Hold an in-progress cleanup past the caller deadline: a retry joins it, with one stop attempt.
        // For a completed failure, clear the fault and retry delete on the same operation.
        // Verify fresh confirmation for failed resources only and root JSONL removal last.
    }
    ```
  - `rewind_refusal_keeps_running_subtree_alive_and_completed_idle_resident_does_not_taint_later_turn` (Review Focus #5):
    ```rust
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rewind_refusal_keeps_running_subtree_alive_and_completed_idle_resident_does_not_taint_later_turn() {
        // 1. Denied spawn_agent (unknown role), list_agents, wait_agent, and no-op interrupt on idle child do NOT add CheckpointTaint::Subagent.
        // 2. Active spawn_agent sets CheckpointTaint::Subagent on prompt 1; /rewind 1 refuses pre-flight while /root/a and /root/a/leaf remain running undisturbed.
        // 3. Wait until /root/a finishes (status=Completed, resident=true, idle). Submit prompt 2 editing foo.rs WITHOUT calling any subagent tool.
        //    Assert prompt 2 has NO CheckpointTaint::Subagent (because has_open_agents() is active-only) and `/rewind 2` succeeds!
    }
    ```

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell post_order_tree_shutdown --offline`
  Expected: FAIL with missing `TreeCleanupCoordinator` / `shutdown_descendants` post-order implementation.

- [ ] **Step 3: Wire `host.rs`, live `/root` status, unified `TreeCleanupCoordinator` & active-only `has_open_agents()`**
  - Update `host.rs` (`finish_session`, `finish_child_session`, `load_child_chat`, `AgentHost::new_session_with_max_turns`, `AgentHost::new_session_with_handles_and_max_turns`, and `SessionWiring::with_prepared_subagent_boot`):
    - Update `SessionWiring::with_prepared_subagent_boot` to accept `SubagentBootV2` and use `SubagentBootV2::load` across **both** `AgentHost::new_session_with_max_turns` and `AgentHost::new_session_with_handles_and_max_turns` (`host.rs:745-800`) to bind `AgentTreeManager` + `AgentControlSlot` whenever `subagents_enabled` and `child_config_resolver` are present.
    - Share one child start/reload path with Task 8. Build the executable `ToolBridge` with `effective_tool_scope`, `can_background_bash`, and `can_delegate`; register only executable coordination tools. For `none`, generate the prompt and declarations from that bridge. For `all`, use the saved prompt and ordered declarations, bypassing `AgentBuilder` rendering/`PromptMode::Full`, disabling dynamic `extension_context` and `reload.rs` `update_system_prompt`, and anchoring direct-vs-deferred classification to the inherited declared names.
    - On create, pass the staged items (with verbatim parent `User(env)`) to `spawn_forked`. On reload for `all`, open the transcript with the saved `effective_system_prompt` and pass `None` for environment override (`load_with_environment_budget(..., None, ...)`) so the persisted `User(env)` is never replaced by a fresh date/branch; preserve `<fork_context>`. Attach the restored `ForkRequestSurface` to request assembly and deferred resolution before permitting sampling or compaction. Verify that both the preflight surface and the sampled surface come from the same source.
    - Mount the shared `live_root_policy: Arc<std::sync::RwLock<SessionPolicy>>` from root `AgentHost` into `TurnCtx`, `AgentTreeManager`, and child creation/reload (`saved.tighten_with(&live)`), ensuring `ToolBridge::with_can_background_bash(...)` is aligned uniformly across `AgentBuilder`, `ToolBridge`, and `BashRegistry`.
    - Bind `AgentTreeManager` to `/root` (`AgentControlView` for `/root`), wire `TurnCtx::inbox_drainer`, initialize `/root` as `AgentStatus::Completed`, wire live `/root` `AgentStatus` updates on root `PromptStarted` / `TurnEnded` / crash cleanup (mapping `Completed|Empty => Completed`, `Cancelled => Interrupted`, `Error|MaxTurnsReached|StationarityEnded => Errored`), enforce `ToolScope` + `AgentCapabilities` on both root and child `ToolBridge`/`AgentBuilder`, and wire `SessionHandle::terminate_agent`.
    - Child sessions: enforce `background_task_auto_wake = false`, `max_turns = 100` (narrowed by `role.max_turns` when set), propagate task log limits from `SessionWiring`.
  - Exercise restricted child and grandchild dispatch: denied `load_skill` never reaches its prepared handler, denied deferred targets never execute through `tool_call`, foreground Bash works, and background arguments and host transfer fail without creating a task. For `none`, assert generated schema and prompt match execution; for `all`, assert unchanged inherited prompt/env/schema, `<fork_context>` carries the execution restrictions across compaction, and visible/bridged disallowed calls return an explicit disallowed-tool error (not `unknown tool`).
  - Implement unified post-order parallel cleanup in `TreeCleanupCoordinator`, `AgentTreeManager::shutdown_descendants()`, `SessionHandle::shutdown_subagents()`, and `SessionHandle::shutdown_tree_with_report()`:
    1. Clarify `SessionHandle::shutdown_subagents(&self) -> Result<(), SubagentError>` vs `SessionHandle::shutdown_tree_with_report(&self) -> Result<tools::TreeCleanupReport, String>`:
       - `shutdown_subagents()` delegates through `TreeCleanupCoordinator` to `AgentTreeManager::shutdown_descendants().await` (stops all non-`/root` descendants bottom-up, awaits `admission_fence`, and syncs their task/changes metadata WITHOUT shutting down the `/root` actor itself). If any descendant fails or has unconfirmed background tasks, it returns `Err(SubagentError::Runtime(...))` so TUI `/new`, `/clear`, and `/delete` paths in `crates/tandrio/src/session_ui/{event_loop,session_ops}.rs` can abort safely while keeping the current `/root` session live; when all descendants stop cleanly, `TreeCleanupCoordinator` caches those confirmed descendant results so a subsequent `shutdown_with_report()` or `shutdown_tree_with_report()` idempotently reuses them (whereas if descendant stop is clean and caller keeps `/root` or aborts only at an unrelated step, cached cleanup avoids double-stopping dead children).
       - `shutdown_tree_with_report()` (plus direct root `delete()` and headless exit) invokes `TreeCleanupCoordinator` at admission (outside the root actor so concurrent callers, timeouts, and retries survive after the root actor exits, with zero double-shutdown or reentrant deadlock!), returning `tools::TreeCleanupReport` (`unconfirmed_agent_paths`, `cleanup_unconfirmed_task_ids`, `timed_out`, `errors`), freezing `TreeAdmissionFence` (`members.close()`) and wakeups across the tree, cancelling or settling in-flight reservations, and keeping the root command loop available for terminal delivery while descendants drain. `SessionHandle::shutdown_with_report(&self) -> Result<tools::ShutdownCleanupReport, String>` delegates on root sessions to `shutdown_tree_with_report().await.map(|r| r.to_shutdown_report())` to keep existing single-session callers compatible, while TUI session-replace / clear / exit callers (`install_prepared_session`, `handle_clear`, `handle_exit` in `crates/tandrio/src/session_ui/session_ops.rs`) prefer formatting unconfirmed `unconfirmed_agent_paths` alongside `cleanup_unconfirmed_task_ids`.
    2. `AgentTreeManager::shutdown_descendants()` walks descendants post-order with independent sibling subtrees in a Tokio `JoinSet` and awaits `admission_fence.wait().await` so every detached background eviction or `PendingSpawnGuard` teardown (each wrapped in `TeardownGuard` so panic/abort records `GuardAbandoned` into cleanup failures before releasing `TaskTrackerToken`) completes cleanly before collecting results. After all descendants settle, `TreeCleanupCoordinator` runs local-only root cleanup (`ConfirmShutdownWithReport` on the root actor, never re-entering tree shutdown from inside the root actor), collecting per-path failures including `/root` and any `GuardAbandoned` records within the shutdown deadline into `TreeCleanupReport`.
    3. Notice that `terminate_agent` / rollback also notifies the terminated direct child's parent `activity_log.notify()` when leaving `PendingInit | Running`, so any active `wait_agent` coalescing window rechecks `has_running_direct_child` promptly. Cache confirmed resource results per path; for any failed or unconfirmed path / task ID, keep ownership handles, log finalizers, and remaining work so a retry on the same `TreeCleanupCoordinator` retries ONLY outstanding items and publishes a fresh `TreeCleanupReport` (replacing the old one-shot `ShutdownGate` and raw actor-local delete path; replaying a cached failure never confirms cleanup).
    4. For `delete()`: only once all descendant and `/root` paths confirm, remove child artifacts first and root JSONL last, keeping sufficient metadata and `TreeCleanupCoordinator` state for retry after a partial unlink. Direct `handle.delete()` tests must exercise this order without first calling a separate tree-shutdown helper.
  - Implement `AgentTreeManager::has_open_agents(&self) -> bool` returning `true` ONLY when at least one non-root node is `PendingInit`, `Running`, has undelivered `Followup`, or holds an active spawn reservation.
  - Use Task 5’s caller-turn side-effect records for accepted spawn/send and effective interrupt. For a user prompt, also finalize its checkpoint taint. Exercise a child agent wake that spawns a grandchild, sends a note and interrupts an active peer: verify one mark for each accepted operation under the child turn ID, no new user prompt index, and no mark after a rejected call or no-op.

- [ ] **Step 4: Run shell host, shutdown & rewind tests + workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell post_order_tree_shutdown --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell rewind_refusal_keeps_running --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/shell/src/host.rs crates/shell/src/lib.rs crates/shell/src/session crates/shell/src/subagents
  git commit -m "feat(shell): wire V2 AgentTreeManager into AgentHost with JoinSet post-order shutdown and active-only rewind checks"
  ```

---

### Task 12: V1 Cutover & Removal — Delete Legacy `SubagentNotice` / V1 Tools & Rewrite Core Shell Integration Suite

**Files:**
- Modify: `crates/protocol/src/conversation.rs`, `crates/protocol/src/conversation/{notice,messages,responses,chat_completions,notice_encode_tests}.rs`
- Modify: `crates/sampler/src/budget.rs`
- Modify: `crates/chat/src/{commands,handle,actor,usage,compact,persist,subagent_notice_tests}.rs`
- Modify: `crates/tools/src/{subagents,bridge,permission,lib}.rs`, `crates/tools/tests/subagents.rs`
- Modify: `crates/shell/src/session/{commands,actor,compact,handle,mod}.rs`, `crates/shell/src/subagents/{control_slot,mod}.rs`, `crates/shell/src/lib.rs`
- Modify: `crates/shell/tests/subagents.rs` and `crates/shell/tests/subagent_modules/{subagent_task4,subagent_task5,subagent_task6,subagent_task8}.rs`
- Modify affected `crates/acp/src/` and `crates/acp/tests/` consumers of shell session/tool APIs in the same cutover so `cargo check --workspace --tests` remains valid.
- Modify (`tandrio` minimal V2 compile bindings — finalized in Tasks 13–16):
  - `crates/tandrio/src/{headless,subagent_resolve,session_ui_tests}.rs`
  - `crates/tandrio/src/ui/{session_view,overlay}.rs`
  - `crates/tandrio/src/session_ui/{event_loop,mod,overlay_build,runtime,session_ops}.rs` and `crates/tandrio/src/session_ui/overlay_build/subagent_refresh_tests.rs`
  - `crates/tandrio/src/tui/{card,rail,render,scrollback,transcript}.rs`
  - `crates/tandrio/src/tui/overlays/subagents.rs`
  - `crates/tandrio/src/tui/app/{mod.rs,session_view.rs,subagent_transcript.rs}`
  - `crates/tandrio/src/tui/app/tests/{rail,rail_preview,subagents}.rs`
  - `crates/tandrio/tests/{subagents_cli,subagent_config_recovery}.rs`

**Interfaces:**
- *Consumes:* All V2 APIs produced in Tasks 1–11.
- *Produces:* Clean codebase with ZERO V1 `SubagentNotice`, `AppendSubagentNotice`, V1 `SubagentControl`, `spawn_subagent`/`send_subagent_message`/`wait_subagent`/`interrupt_subagent`/`list_subagents`, or V1 `SubagentStatus`. Updates `SessionEvent::SubagentUpdated` to `snapshot: AgentSnapshotV2` and `SessionEvent::SubagentTranscript` to carry `correlation: AgentEventCorrelation` + `event: Box<SessionEvent>`.

- [ ] **Step 1: Migrate V1 shell integration suite to V2 contracts before removing V1 shims**
  Update `crates/shell/tests/subagents.rs` and `crates/shell/tests/subagent_modules/subagent_task{4,5,6,8}.rs` to invoke V2 tools (`spawn_agent`, `send_agent_message`, `wait_agent`, `interrupt_agent`, `list_agents`) and assert V2 contracts (`AgentPath`, `AgentStatus`, `AgentMessage`, `TurnAborted`, `AgentControl`).

- [ ] **Step 2: Run tests to verify current V1->V2 migration delta**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --test subagents --offline`
  Expected: FAIL until V1 shims are removed and `SubagentUpdated`/`SubagentTranscript` switch cleanly.

- [ ] **Step 3: Remove V1 subagent types, tools, notices & bridges cleanly**
  - Remove `ConversationItem::SubagentNotice` and `SubagentNotice*` from `protocol`, `sampler`, `chat`, `shell` (keeping `AgentMessage` intact across all 8 `compact.rs` notice-retention sites from Task 5 and removing `SubagentNotice` arms), and `tandrio/src/tui/transcript.rs` / `render.rs` / `scrollback.rs`.
  - Remove V1 `SubagentControl`, `SubagentStatus`, `SubagentDelivery`, `SubagentSnapshot`, `*_subagent*` tool structs, `ToolBridge::{register_subagents, subagent_control, close_all_subagents, shutdown_subagents}`, and V1 `AUTO_ALLOW_TOOLS` entries from `crates/tools`; `AgentControl` and `ToolBridge::agent_control()` are the sole control interfaces.
  - Remove `SessionCommand::AppendSubagentNotice`, `SessionHandle::{subagent_control, subagents}` V1 forms (retaining `SessionHandle::shutdown_subagents` as the V2 non-root-closing descendant-stop wrapper in Task 11 alongside `shutdown_tree_with_report`), and V1 `NoticeBoard`/`SubagentRecord` remnants from `crates/shell`.
  - Switch `SessionEvent::SubagentUpdated { snapshot: AgentSnapshotV2 }` and `SessionEvent::SubagentTranscript { correlation: AgentEventCorrelation, event: Box<SessionEvent> }` across `shell` and `tandrio`, and apply minimal compile-compatible V2 bindings to all listed `crates/tandrio` files so `--workspace --tests` passes cleanly before Tasks 13–16 implement `[subagents]` config, full tree TUI behavior, and headless correlation tests.
  - Migrate affected ACP consumers to the V2 control and event contracts in this commit; preserve the existing ACP wire projection. Task 17 covers native and compatibility client behavior.

- [ ] **Step 4: Run the affected suites, ACP client tests & workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p agent --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p chat --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p acp --test subagents --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: The six core suites and ACP subagent client tests pass, and `--workspace --tests` compiles cleanly.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/protocol crates/sampler crates/chat crates/tools crates/shell crates/acp \
    crates/tandrio/src/headless.rs crates/tandrio/src/subagent_resolve.rs crates/tandrio/src/session_ui_tests.rs \
    crates/tandrio/src/ui crates/tandrio/src/session_ui crates/tandrio/src/tui \
    crates/tandrio/tests/subagents_cli.rs crates/tandrio/tests/subagent_config_recovery.rs
  git commit -m "refactor: cut over from V1 subagent notices/tools/status to MultiAgent V2"
  ```

---

## Phase 3: Configuration, TUI, Headless, ACP & Spec §9 Acceptance

### Task 13: Tandrio Config & Resolver — `[subagents]` TOML Config (`max_resident`, `WaitBounds`, Custom Roles) & V2 Reload Verification

**Files:**
- Modify: `crates/tandrio/src/config.rs:32-75,363-500`
- Modify: `crates/tandrio/src/lib.rs:56-79`
- Modify: `crates/tandrio/src/subagent_resolve.rs`
- Modify: `crates/shell/src/session/reload.rs` (`scan_roles_for_reload`)
- Modify: `crates/tools/src/auto_mode.rs`, `crates/shell/src/aux_model/approval.rs` (protect `.agents/agents` / `~/.agents/agents`)
- Modify: `crates/tools/src/subagents.rs`, `crates/shell/src/session/tool_calls.rs` (`role_default_fork_turns` + `enrich_spawn_agent_projection` `fork_turns` precedence alignment)
- Modify: `crates/tandrio/tests/cli_config.rs`
- Modify: `crates/tandrio/tests/subagent_config_recovery.rs`
- Modify: `crates/tandrio/src/session_ui/overlay_build/subagent_refresh_tests.rs`

**Interfaces:**
- *Consumes:* `tools::WaitBounds`, `agent::{AgentRole, RoleCatalog}`, `shell::{ChildConfigResolver, PersistedChildConfig, ChildSessionConfig, SessionWiring}`.
- *Produces:*
  - `[subagents]` TOML section in `FileConfig` / `AppConfig`: `max_resident: usize` (default `4`), `wait_bounds: WaitBounds` (default `10_000 / 30_000 / 3_600_000`), `role_catalog: RoleCatalog` assembled across the 6-layer precedence (`project .tandrio/agents/*.md` > `project .agents/agents/*.md` > `user $TANDRIO_HOME/agents/*.md` > `user ~/.agents/agents/*.md` > `[subagents.roles.<name>]` TOML > 3 embedded built-ins `{default,explorer,reviewer}.md`; including `can_background_bash`, `fork_turns`, `output`, `prompt_mode`, `max_turns`), loaded once at root startup with loaded role names logged (preserving existing manual `/reload` via `reload.rs` synced to this 6-layer precedence + 3 embedded built-ins; automatic `.md` hot-reload is not required).
  - V2 `SourceChildConfigResolver` restores `effective_tool_scope`, delegation and Bash flags, saved `output` schema, the optional fork request surface, and the original configuration and credential sources.

- [ ] **Step 1: Write failing config and V2 recovery tests**
  In `crates/tandrio/tests/cli_config.rs`, add:
  ```rust
  #[test]
  fn config_rejects_invalid_wait_bounds_and_allows_zero_max_resident_with_custom_roles() {
      // Valid: max_resident = 0 and custom [subagents.roles.auditor] with allowed_tools = ["read_file", "grep"], can_delegate = false.
      // Assert cfg.max_resident_subagents == 0 and cfg.role_catalog.get("auditor").unwrap().can_delegate == false.
      // Also assert TOML [subagents.roles.reviewer] fails startup (built-in collision), while project .md reviewer.md overrides built-in reviewer cleanly.
      // Invalid: wait_min_ms = 0, wait_default_ms < wait_min_ms, wait_default_ms > wait_max_ms -> Err(ConfigError::_).
  }
  ```
  In `crates/tandrio/tests/subagent_config_recovery.rs`, add `v2_reload_fails_explicitly_on_missing_credential_or_changed_source_without_plaintext_secrets` (Review Focus #5): builds `PersistedChildConfig` v2 via `ChildConfigResolver`, asserts serialized JSON contains zero secret substrings (`sk-...`), removes env var -> asserts `Err(ReloadConfigError::CredentialMissing)`, mutates TOML file -> asserts `Err(ReloadConfigError::ConfigChanged)`, and confirms child `.jsonl` stays readable.

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --test cli_config config_rejects_invalid_wait_bounds --offline`
  Expected: FAIL because `[subagents]` config fields are not parsed yet.

- [ ] **Step 3: Implement `[subagents]` TOML parsing, validation & V2 `SourceChildConfigResolver`**
  - In `crates/tandrio/src/config.rs` and `crates/shell/src/session/reload.rs`: parse `[subagents]` (`max_resident`, `wait_min_ms`, `wait_default_ms`, `wait_max_ms`, `roles`), validate `WaitBounds::validate()` (`0 < min <= default <= max`), validate `[a-z0-9_-]+` unique role names & valid `ThinkingLevel` / `fork_turns` / `prompt_mode` / flat-object `output`, and merge TOML custom roles (`upsert_custom`, failing startup on invalid TOML or built-in collision) atop the 3 embedded built-ins, then overlay the 4 `.md` layers (`~/.agents/agents/*.md` -> `$TANDRIO_HOME/agents/*.md` -> `.agents/agents/*.md` -> `.tandrio/agents/*.md` via `upsert_md_override`, logging warnings and skipping malformed `.md` files without failing startup); log loaded role names at root startup and keep `crates/shell/src/session/reload.rs` (`scan_roles_for_reload`) synced to this same 6-layer precedence + 3 embedded built-ins for manual `/reload` (no automatic hot-reload required). In `crates/tools/src/auto_mode.rs` (`match_path_patterns`), `crates/shell/src/host.rs` protected roots, and `crates/shell/src/aux_model/approval.rs` (`APPROVAL_SYSTEM_PROMPT`), protect `.agents/agents` and `~/.agents/agents` alongside `.tandrio/` and `$TANDRIO_HOME/` so Auto-mode fast path cannot silently write or tamper with agent role definitions. Also expose `role_default_fork_turns` on `AgentControl` (`control_slot.rs`/`control_view.rs`/`manager.rs`) so `crates/tools/src/subagents.rs` (`SpawnAgentTool::classifier_projection`) + `crates/shell/src/session/tool_calls.rs` (`enrich_spawn_agent_projection`) compute `effective_fork_turns` via `explicit > role > all` and resolve `effective_target_provider` / `effective_target_model` / `cross_provider` accurately when `fork_turns` is omitted.
  - In `crates/tandrio/src/lib.rs`: pass `max_resident_subagents`, `wait_bounds`, and `role_catalog` into `session_wiring_from_app_config`.
  - Test a previously granted command after the root installs a matching `BashEnforcement::RequireSandbox` (via `bash_requires_sandbox = true` config / root policy) or `RuleAction::Deny` rule. The resident child, its grandchild, and the child after eviction/reload (including cold reload under `SourceChildConfigResolver` + `tighten_session_policy`) must all observe the denial. Include a request paused at approval when the policy changes. A more permissive current policy must still preserve the creation-time ceiling (and editing `[subagents.roles.<name>]` in current TOML or `.md` role files on disk must never widen a reloaded child's saved `effective_tool_scope` or `can_background_bash` or change its saved `output` contract).
  - In `crates/tandrio/src/subagent_resolve.rs`, restore the saved role, execution ceiling, and `output` schema (preserving `"auto"` permission mode plus `small_model`, `tandrio_home`, and `protected_skill_roots` forwarding, with child `auto_title_enabled = false` and `effort_auto = false`), and restore the exact persisted `all` prompt, verbatim `<environment_context>`, ordered declarations, and route/effort (post-`effort_auto`) from the verified write-once sidecar (`nofollow`) without rerendering or reading them from a current parent's registry. Rebuild executable handlers from verified original sources and intersect the saved policy with `live_root_policy`. Preserve explicit `ReloadConfigError` (`MissingForkSurface` for missing/corrupt `all` sidecar, plus `SourceMissing`/`ConfigChanged`/`CredentialMissing`/`EphemeralConfig`); keep the transcript readable. Test both local eviction/reload and disk reopen after the parent changes its tool surface and date/branch context; verify the saved prefix (`tools` + `System` + `User(env)`) is unchanged and the execution ceiling does not widen.

- [ ] **Step 4: Run config and recovery tests & workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --test cli_config --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --test subagent_config_recovery --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/tandrio/src/config.rs crates/tandrio/src/lib.rs crates/tandrio/src/subagent_resolve.rs crates/tandrio/tests/cli_config.rs crates/tandrio/tests/subagent_config_recovery.rs crates/tandrio/src/session_ui/overlay_build/subagent_refresh_tests.rs
  git commit -m "feat(tandrio): add [subagents] TOML config, wait bounds, custom roles, and V2 recovery"
  ```

---

### Task 14: Tandrio TUI Part 1 — Permission Path Attribution, `AllowSession` Isolation & Tree `/tasks` Panel

**Files:**
- Modify: `crates/tandrio/src/permission_ui.rs`
- Modify: `crates/tandrio/src/session_ui/{commands,session_ops,input,overlay_build}.rs`
- Modify: `crates/tandrio/src/tui/{card.rs,overlays/permission.rs,overlays/tasks.rs,app/cards.rs}`
- Modify: `crates/tandrio/src/tui/app/tests/{permission,modals}.rs`
- Modify: `crates/tandrio/src/session_ui_tests.rs`

**Interfaces:**
- *Consumes:* `tools::{PermissionDecision::AllowSession, PermissionPreview::{source_agent_path, source_session_id}, TaskRecordSnapshot::{owner_agent_path, owner_session_id}}`, `shell::SessionHandle::{list_tree_tasks, read_tree_task_log_page, kill_tree_task}`.
- *Produces:*
  - Permission card header displaying true `source_agent_path`, `AllowSession` reply on `"a"`/`"A"` (never calling `/root`'s `self.permission.grant`), and targeted `source_session_id` ask cancellation
  - Tree-scoped `/tasks` overlay (`TasksState` & `TasksViewMode::LogPage` keyed by `(owner_session_id, task_id)`) showing canonical `[/root]` / `[/root/build]` owner badges and dispatching log reads & kills to `(owner_session_id, task_id)`

- [ ] **Step 1: Write failing permission-path, `AllowSession` & tree `/tasks` tests**
  In `crates/tandrio/src/tui/app/tests/permission.rs`, `crates/tandrio/src/session_ui_tests.rs`, and `crates/tandrio/src/tui/app/tests/modals.rs`, add:
  - `tui_permission_card_displays_grandchild_path_and_allow_session_isolates_grants` (Review Focus #3):
    ```rust
    #[tokio::test]
    async fn tui_permission_card_displays_grandchild_path_and_allow_session_isolates_grants() {
        // 1. Enqueue PermissionAsk with preview.source_agent_path = Some("/root/build/recovery") and source_session_id = Some("sess-rec").
        //    Assert rendered permission card buffer contains "/root/build/recovery".
        // 2. Drive UI `"a"` input handling (`session_ui/commands.rs`) -> assert reply channel receives PermissionDecision::AllowSession,
        //    and root InteractivePermission::is_granted(&grant) remains FALSE!
        // 3. Enqueue sibling ask (source_session_id = "sess-rev"); drop/cancel "sess-rec" -> assert only "sess-rec" ask is dropped while "sess-rev" stays active.
    }
    ```
  - `tui_tasks_overlay_labels_owner_agent_path_and_routes_by_composite_key`:
    - Open `/tasks` with two identically named tasks owned by `/root` (`sess-root`, `t1`) and `/root/build` (`sess-build`, `t2`); assert rendered rows contain `"[/root]"` and `"[/root/build]"`, selecting `t2` opens `LogPage { owner_session_id: Some("sess-build"), task_id: "t2", .. }`, and pressing `x` dispatches `kill_tree_task(Some("sess-build"), "t2")`.

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio tui_permission_card_displays_grandchild --offline`
  Expected: FAIL with missing `AllowSession` / `/tasks` owner path rendering.

- [ ] **Step 3: Implement permission path card, `AllowSession` routing & tree `/tasks` composite keying**
  - In `crates/tandrio/src/session_ui/commands.rs` (around line 370): on `"a" | "A"`, reply with `PermissionDecision::AllowSession` instead of calling `self.permission.grant(g)` (each session's `PermissionHandle` / `ChildPermissionHandle` stores the grant strictly locally when receiving `AllowSession`).
  - In `crates/tandrio/src/tui/card.rs`, `app/cards.rs`, `overlays/permission.rs`, `session_ui/session_ops.rs`: display `source_agent_path` in card header, update `permission_should_drop(status: AgentStatus, resident: bool) -> bool` to `!resident || matches!(status, AgentStatus::Interrupted | AgentStatus::Completed | AgentStatus::Errored | AgentStatus::Shutdown)`, and drop stale queued/active asks strictly by `source_session_id`.
  - In `crates/tandrio/src/tui/overlays/tasks.rs` & `session_ui/{overlay_build,input}.rs`: add `owner_session_id: Option<String>` alongside `task_id` in `TasksViewMode::LogPage`, update `refresh_tasks` / `receive_log_page` to match `(owner_session_id, task_id)`, render canonical `owner_agent_path` badge (`[/root]`, `[/root/build]`), and route `read_tree_task_log_page` / `kill_tree_task` through `SessionHandle`.

- [ ] **Step 4: Run permission, modals & `session_ui` tests + workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio tui::app::tests::permission --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio tui::app::tests::modals --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio session_ui --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/tandrio/src/permission_ui.rs crates/tandrio/src/session_ui crates/tandrio/src/tui/card.rs crates/tandrio/src/tui/app/cards.rs crates/tandrio/src/tui/overlays/permission.rs crates/tandrio/src/tui/overlays/tasks.rs crates/tandrio/src/tui/app/tests/permission.rs crates/tandrio/src/tui/app/tests/modals.rs crates/tandrio/src/session_ui_tests.rs
  git commit -m "feat(tandrio): isolate AllowSession child grants, show agent path on permission card, and scope /tasks by owner path"
  ```

---

### Task 15: Tandrio TUI Part 2 — Tree `/agents`, Multi-Level `subagent_view_stack`, Progress Rows (`note` Non-Running) & V2 History Restore

**Files:**
- Modify: `crates/tandrio/src/ui/{session_view,overlay,input_event}.rs`
- Modify: `crates/tandrio/src/session_ui/{event_loop,runtime,session_ops}.rs`
- Modify: `crates/tandrio/src/tui/{overlays/subagents.rs,app.rs,app/subagent_transcript.rs,app/session_view.rs,app/input.rs,app/navigation.rs,transcript.rs,render.rs,scrollback.rs,rail.rs}`
- Modify: `crates/tandrio/src/tui/app/tests/{subagents,rail,rail_preview,composer}.rs`

**Interfaces:**
- *Consumes:* `tools::{AgentSnapshotV2, AgentStatus, AgentMessageMode, AgentPath}`, `protocol::{AgentMessageItem, TurnAbortedItem}`, `shell::SessionEvent`.
- *Produces:*
  - Tree-indented `/agents` overlay displaying canonical path, role, 6-state `AgentStatus`, residency (`resident`/`unloaded`), resumability / reload failure, and active tool summary
  - Multi-level `subagent_view_stack: Vec<SubagentTranscriptView>` with `Enter` drill-down and `Esc` pop-to-parent while keeping composer input & `Ctrl+C` bound to `/root`
  - Parent transcript progress aggregation where `send_agent_message(mode="note")` never draws idle agents as `running`, and history restore/reconnect renders `AgentMessage` + `TurnAborted` without duplicate rows

- [ ] **Step 1: Write failing tree `/agents`, multi-level view stack & `note` non-running tests**
  In `crates/tandrio/src/tui/app/tests/subagents.rs` & `rail.rs`, add:
  - `tui_note_message_does_not_mark_idle_agent_running` (Review Focus #4):
    ```rust
    #[test]
    fn tui_note_message_does_not_mark_idle_agent_running() {
        let mut v = TuiView::new();
        v.apply_event(&SessionEvent::SubagentUpdated { snapshot: completed_snap("sess-build", "/root/build") });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "send_agent_message".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: r#"send_agent_message /root/build note"#.into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
        assert_eq!(v.subagent_row_status_label("/root/build"), Some("completed"));
    }
    ```
  - `tui_multilevel_transcript_stack_drills_to_grandchild_and_returns_to_child_with_root_input`:
    ```rust
    #[test]
    fn tui_multilevel_transcript_stack_drills_to_grandchild_and_returns_to_child_with_root_input() {
        // Open "/root/build" -> press Enter on nested "/root/build/recovery" row -> assert v.subagent_view_stack.len() == 2
        // and active view path == "/root/build/recovery". Type text & Enter -> assert submission routes to /root (emits root Submit action).
        // Press Esc -> assert stack pops cleanly to len == 1 ("/root/build"); press Esc -> stack is empty (back on /root).
    }
    ```
  - `tui_agents_overlay_renders_tree_indentation_and_6_states`: verifies DFS canonical tree sorting, `AgentPath::depth()` indentation, all 6 `AgentStatus` labels, `resident`/`unloaded`, and `reload_failure` hints.

- [ ] **Step 2: Run tests to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio tui_note_message_does_not_mark --offline`
  Expected: FAIL with missing V2 tree stack / `note` handling.

- [ ] **Step 3: Implement tree `/agents`, `subagent_view_stack` & V2 transcript/rail rendering**
  - Update `crates/tandrio/src/tui/overlays/subagents.rs`: display tree-indented rows sorted by DFS canonical path order (`AgentPath::depth()` for visual indent), showing path, role, 6-state status (`pending_init`, `running`, `completed`, `errored`, `interrupted`, `shutdown`), residency, resumability/reload error, and tool activity.
  - Update `crates/tandrio/src/tui/app/subagent_transcript.rs`, `app.rs`, `navigation.rs`, `input.rs`: replace single `subagent_view: Option<_>` with `subagent_view_stack: Vec<SubagentTranscriptView>`, index mirrors by `session_id`, route `SubagentTranscript` events at any depth using `correlation.session_id`, allow Enter on nested child rows to push onto stack and `Esc` to pop back to exact parent view, while keeping composer input & `Ctrl+C` routed to `/root`.
  - Update `crates/tandrio/src/tui/{transcript,render,scrollback,rail}.rs`: map V2 tool names (`spawn_agent`, `send_agent_message`, `wait_agent`, `interrupt_agent`, `list_agents`), keep `mode="note"` off `running`, render `AgentMessage` and `TurnAborted` cleanly on history restore & reconnect without duplicate rows.

- [ ] **Step 4: Run TUI subagent & rail tests + workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio tui::app::tests::subagents --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio tui::app::tests::rail --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/tandrio/src/ui crates/tandrio/src/session_ui crates/tandrio/src/tui
  git commit -m "feat(tandrio): add tree /agents overlay, multi-level transcript view stack, and V2 progress rendering"
  ```

---

### Task 16: Tandrio Headless & Host Event Correlation — Tree Diagnostics & Bounded Exit Semantics

**Files:**
- Modify: `crates/tandrio/src/headless.rs:1-225`
- Modify: `crates/tandrio/tests/{subagents_cli,headless}.rs`

**Interfaces:**
- *Consumes:* `shell::{SessionHandle::shutdown_tree_with_report, SessionEvent}`, `tools::TreeCleanupReport`.
- *Produces:* Headless runner keeping root final text exclusively on `stdout`, emitting canonical-path lifecycle diagnostics & per-path unconfirmed failures on `stderr`, and enforcing exit code `1` on unconfirmed tree or root cleanup via a single unified tree shutdown call.

- [ ] **Step 1: Write failing headless tree cleanup & correlation tests**
  In `crates/tandrio/tests/subagents_cli.rs`, add `headless_unconfirmed_grandchild_cleanup_prints_path_to_stderr_and_exits_nonzero_while_keeping_stdout_clean` (Review Focus #5):
  ```rust
  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn headless_unconfirmed_grandchild_cleanup_prints_path_to_stderr_and_exits_nonzero_while_keeping_stdout_clean() {
      // Spawn 3-level tree (/root -> /root/build -> /root/build/recovery) in headless mode;
      // root outputs final text "ROOT_FINAL_TEXT"; inject ShutdownTestHold failure on /root/build/recovery.
      // Assert stdout == "ROOT_FINAL_TEXT\n" (no child text leaked),
      // stderr contains "/root/build/recovery", root cleanup ran in the same unified shutdown_tree_with_report pass, and exit_code == 1.
      // Also capture SessionEvent stream and assert TaskStarted/SubagentTranscript carry complete AgentEventCorrelation fields.
  }
  ```

- [ ] **Step 2: Run test to verify failure**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --test subagents_cli headless_unconfirmed_grandchild --offline`
  Expected: FAIL.

- [ ] **Step 3: Update `crates/tandrio/src/headless.rs` and tests**
  - Update `run_headless`: emit canonical path diagnostics on `stderr` for `SessionEvent::SubagentUpdated`, and replace the legacy three-step post-turn sequence (`handle.subagents()` + `handle.shutdown_subagents()` + `handle.shutdown_with_report()` in `crates/tandrio/src/headless.rs:118-151`) with:
    1. Await `handle.shutdown_tree_with_report().await` once (via `TreeCleanupCoordinator`, which post-order shuts down all descendants and then runs root local cleanup without double-shutdown or reentrancy);
    2. Drain remaining buffered events (`while let Ok(event) = events.try_recv()`) and/or final `handle.agent_snapshots().await` so any child transitions during shutdown are emitted in canonical path format (`subagent <canonical_path> <status>`) on `stderr`;
    3. Inspect the returned `TreeCleanupReport`: if any descendant or `/root` path is unconfirmed or any background task ID is in `cleanup_unconfirmed_task_ids`, print every unconfirmed canonical path and task ID to `stderr` and set `exit_code = 1`.
  - Update `crates/tandrio/tests/{subagents_cli,headless}.rs` to cover V2 `AgentSnapshotV2` and `AgentEventCorrelation` fields.

- [ ] **Step 4: Run headless & CLI tests + workspace check**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --test subagents_cli --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --test headless --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  ```
  Expected: PASS.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/tandrio/src/headless.rs crates/tandrio/tests/subagents_cli.rs crates/tandrio/tests/headless.rs
  git commit -m "feat(tandrio): emit V2 canonical path diagnostics and exit nonzero on unconfirmed headless tree cleanup"
  ```

---

### Task 17: End-to-End Spec §9 Acceptance Matrix & Full Workspace Verification Gate

**Files:**
- Create: `crates/shell/tests/multiagent_v2_acceptance.rs`
- Modify: `crates/acp/src/{extensions,gateway,subagents}.rs`, `crates/acp/tests/subagents.rs`.

**Interfaces:**
- *Consumes:* Complete MultiAgent V2 stack (`AgentHost`, `SessionWiring`, `RoleCatalog`, `WaitBounds`, 5 V2 tools, `SubagentBootV2`, `AgentTreeManager`, `TaskRegistry`).
- *Produces:* Shell acceptance tests for the ten §9 scenarios, supplemented by protocol, configuration, TUI, headless, and ACP client tests in their owning crates.

- [ ] **Step 1: Write all 10 Spec §9 acceptance scenario tests in `crates/shell/tests/multiagent_v2_acceptance.rs`**
  Cover the shell behavior of every row of Spec §9 using deterministic barriers / `Notify` / controllable clocks and at least one real spawned Bash process:
  1. `s9_01_multi_level_tree_concurrent_duplicate_and_cross_tree`:
     ```rust
     #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
     async fn s9_01_multi_level_tree_concurrent_duplicate_and_cross_tree() {
         // Spawn /root/build -> /root/build/recovery; sibling same-name /root/review/recovery succeeds;
         // barrier concurrent duplicate spawn("alpha") under /root -> one Ok, one Err(name_conflict);
         // Retry a lost accepted spawn/send receipt while pending and after unrelated traffic: same receipt, one side effect.
         // cross-tree session UUID target returns not_found; list_agents(path_prefix="build") excludes /root/builder.
     }
     ```
  2. `s9_02_fork_all_vs_none_and_unclosed_tool_boundary`: verify inherited summaries, boundary and repaired tool results for `all`; `none` (default for built-in `explorer`/`reviewer`, or explicit `fork_turns="none"`) excludes parent history and uses its own role (including `prompt_mode: full` making `instructions` the system prompt, and `role.output` JSON guidance). Neither inherits grants or live Bash handles. Verify minimum-skeleton preflight rejection and first-sampling compaction when only full history exceeds the budget. Capture the parent adapter request that generated the spawn and the child's actual first sampling request; verify byte-identical `tools`, `System` (no double `extension_context`), `User(env)`, and pre-cutoff dialogue prefix (plus Anthropic `messages.rs` `tools`/`system`/`prev` cache-control alignment). Verify `<fork_context>` sits after `TurnAborted` (and before `Followup`), embeds immutable execution restrictions (`ask_user` unavailable, allowed tools, delegation/foreground-only Bash, and any `role.output` format), and survives multi-turn compaction after a turn-2 `Followup`. Verify `prompt_mode: full` is forced to `Extend` when effective `fork_turns == all`. Explicitly passing `fork_turns: "all"` with `explorer` overrides its `fork_turns: none` default: assert coordination declarations remain unchanged while disallowed calls (including `write_file`, `ask_user`, and `spawn_agent`) return explicit disallowed-tool errors (not `unknown tool`) and never execute, and no child role duties were added. Verify a narrow child (`explorer` with explicit `fork_turns: "all"` plus a parent-deferred MCP tool) still discovers and calls that deferred tool via `tool_search`+`tool_call`, and a parent-inline tool stays directly callable after MCP refresh. Repeat with a foreground-only Bash role: the inherited background schema stays unchanged, but arguments, transfer, and task tools are denied while foreground execution works. Include a registry refresh between parent sampling and spawn, and check the same inherited surface on later turns and after reload.
  3. `s9_03_config_precedence_role_intersection_and_approval_isolation`: cover 6-layer `.md` + TOML role discovery (`project .tandrio > project .agents > user $TANDRIO_HOME > user ~/.agents > config.toml > builtin`), 3 embedded built-in roles (`default`, `explorer`, `reviewer`; built-in `worker` removed -> `agent_type="worker"` returns `invalid_arguments` unless user-defined), hyphenated role names (`[a-z0-9_-]+`, e.g. `security-reviewer`), same-name `.md` overriding built-in, `Available roles` rendered in system prompt rather than `spawn_agent` tool schema, Auto-mode protected-path escalation on `.agents/agents/*.md` and `~/.agents/agents/*.md`, `enrich_spawn_agent_projection` resolving `effective_fork_turns` (`explicit > role > all`) and `default_model`/`cross_provider` when `fork_turns` is omitted, `fork_turns="all"` capturing post-`effort_auto` effective thinking level while keeping child `effort_auto = false` / `auto_title_enabled = false`, bad `.md` warn-and-skip (missing `name`/`description`, `name != file_stem`, unknown built-in tool while permitting dynamic MCP tool names, invalid `fork_turns`/`thinking-level`, naming skipped path + fallback layer) vs TOML startup failure, `fork_turns` precedence (`explicit > role > all`, so built-in `explorer`/`reviewer` omitting `fork_turns` resolve to `none` and allow explicit `model`, whereas explicit `fork_turns: "all"` overrides them and rejects `model`), 7-level `thinking-level` mapping (`medium` -> `high` on a `low`/`high`-only model), legal override, and pre-reservation rejection of effective `all` + explicit `model` (including `"inherit"` and blank) at capacity without op-table entry, eviction, or stopping a background job. A delegating `all` parent with `write_file` visible but blocked forks a child whose role permits writing; the grandchild still sees the declaration but gets a disallowed-tool error (not `unknown tool`) and cannot execute it before or after reload. Separately check a denied deferred target through `tool_call` and a denied prepared skill, with no handler invocation, plus `ReloadConfigError::MissingForkSurface` history-only recovery when the `fork_surface` sidecar is missing/corrupt. Concurrent approvals (including `PermissionMode::Auto` inheriting root live while remaining read-only on children) stay with their origin; live policy tightening remains enforced after reload.
  4. `s9_04_delivery_modes_running_idle_evicted_and_reload_failure`: `note` doesn't wake idle; `steer` joins running turn; `queue` holds until current turn ends then starts next turn with reset 100-loop budget via lossless `on_turn_finished_and_claim_next` (even under `SessionEvent` broadcast lag); parallel tool group finishes before delivery; eligible messages delivered once in sequence order across eviction, including earlier notes alongside a finishing-turn steer and deferred queue delivery next turn; reload failure returns distinguishable `not_resumable` cause.
  5. `s9_05_turn_terminal_routing_wait_cursors_and_timeout_bounds`: single `<= 8 KiB` UTF-8-truncated `TurnResult` to direct parent (persisted on idle parent immediately); verify `role.output` validation for a role declaring `output` (valid JSON -> `completed`; invalid JSON / schema mismatch -> `errored` without yielding, delivering both format error explanation and raw text in `TurnResult`); delay A’s terminal until B is running on the same actor; assert one A body and activity, B still owns its slot and is ineligible for eviction; once an idle-persisted `TurnResult` is actually submitted in `/root`'s next sampling request (even with interleaved `BackgroundTaskNotice` or higher forked `notice_seq`), `on_sampling_submitted` -> `mark_delivered_seen_for_messages` ensures a subsequent `wait_agent` does not return stale activity or swallow newer inbox mail; `wait_agent` handles backlog/new/interjection (`ParentInputWatch` on `/root` only)/cancel/timeout/clamp without consuming bodies or spinning, enforces the `1_500 ms` direct-child terminal coalescing window (summary-only merge while other direct children run; early exit on `/root` input, non-terminal message, cancel, or all direct children done; individual bodies delivered once), and preserves symmetric photo-finish behavior (simultaneous user input / message / child terminal: construct result -> unsubscribe -> commit cursor up to reported snapshot; user-input win returns `timed_out: false` with `"Wait interrupted by new input."` leaving cursor untouched; whichever side wins, losing side stays pending for next delivery).
     Also submit a later `steer` while an earlier `queue` is held: only the exact sampled message is marked read, and `wait_agent` can still observe the queued activity without consuming its body.
  6. `s9_06_capacity_contention_and_evicted_parent_with_running_grandchild`: root + 4 slots shared across depths; concurrent spawn/reload retry-eviction loops never exceed cap (`max_resident > 4` also supports >4 hops with zero depth cap); failed init or cancelled mid-await Future (`PendingSpawnGuard`) releases slot & placeholder cleanly; `residency_gate` read pin skips busy victims for next LRU candidate; all-busy returns `capacity_exceeded`; 2-tier LRU eviction respects `permission_waiting_count`; evicted parent receives grandchild `TurnResult` in inbox.
  7. `s9_07_long_lived_subagent_real_bash_ownership`: real `bash` background process stays alive after child turn ends; parent/sibling `get_task_output`/`kill_task` rejected; follow-up turn reads real output in child; neither a child's nor the caller's own natural background Bash exit wakes an in-flight `wait_agent` (child exit stays in child without waking parent, and caller's own `BackgroundTaskNotice` still delivers only at the turn boundary or via explicit `get_task_output`).
  8. `s9_08_interrupt_eviction_terminate_and_root_shutdown`: interrupt cancels foreground & keeps background Bash; eviction stops victim's Bash while sibling's continues; cancelled mid-eviction spawn completes detached victim teardown cleanly and rejects late mail behind shutdown; `terminate_agent` sets `Shutdown` recursively; root `JoinSet` post-order shutdown awaits `TreeAdmissionFence`, covers grandchildren + concurrent spawns without restarting sampling; direct root delete aggregates root and leaf failures, retries outstanding resources, and deletes the root record last.
  9. `s9_09_persistence_v2_only_and_lazy_reload`: reopen V2 tree only (reject V1 while skipping `.jsonl.meta.json` sidecars), stable paths, credential/secret isolation, lazy child reload without waking ancestors, no replay of pre-restart turns/PIDs/old terminal broadcasts.
  10. `s9_10_transcript_usage_and_rewind_refusal`: multi-party messages traceable with zero duplicate usage/rows across compaction/reconnect, `/rewind` pre-flight refusal keeps in-flight tree untouched, and an idle completed child permits later unrelated root rewinds. Assert nested operations are recorded against the initiating agent wake.

- [ ] **Step 2: Run the acceptance suite to verify any subtle integration failures**
  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --test multiagent_v2_acceptance --offline`
  Expected: PASS.

- [ ] **Step 3: Verify ACP on the existing server and client fixture**
  - Extend `crates/acp/tests/subagents.rs` to exercise a root request with nested child work. Preserve the native projection gate: ACP V2 uses native events without a separate opt-in; ACP V1 uses native events with top-level `subagents`, and standard tool-progress fallback without it. Check root progress and final output in all cases, correct child routing, and no Tandrio-specific attribution on an unnegotiated connection (including a native ACP V2 connection).
  - Negotiate Tandrio attribution independently through `crates/acp/src/extensions.rs` (`advertise_meta` / `negotiate`: add `agentEvents: {}` under `version: 1`; preserve existing `queue`, `steer`, `taskKill`, and `legacyModelSelection` keys). Emit the extra metadata only on a negotiated connection, under `_meta.tandrio` on ACP update frames that permit metadata (`subagent_update`, `tool_call`, `tool_call_update`), with camelCase fields `agentPath`, `rootSessionId`, `parentSessionId`, `sessionId`, and when applicable `turnId` and `toolCallId`. Preserve the native/fallback event kinds; do not emit a second copy of the child output. Native `subagents` support by itself must not enable this extension.
  - Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p acp --test subagents --offline`.

- [ ] **Step 4: Run full per-crate verification gate across the entire workspace**
  Run:
  ```bash
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo check --workspace --tests --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p agent --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p chat --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p mcp --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p skills --offline
  CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p acp --offline
  ```
  Expected: All ten crates and workspace check exit 0, including both negotiated and unnegotiated ACP assertions.

- [ ] **Step 5: Commit**
  ```bash
  git add crates/shell/tests/multiagent_v2_acceptance.rs crates/acp/src crates/acp/tests/subagents.rs
  git commit -m "test: verify MultiAgent V2 request inheritance and ACP client contracts"
  ```
