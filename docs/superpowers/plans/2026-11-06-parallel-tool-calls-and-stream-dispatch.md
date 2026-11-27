# Parallel Tool Calls & Stream-Time Immediate Dispatch Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Enable model-level parallel tool calling negotiation (`parallel_tool_calls`) across all supported API backends and dispatch completed tool calls immediately during SSE streaming (`ToolCallReady`) without waiting for the entire response stream to finish.

**Architecture:** `ConversationRequest` gains a transient `parallel_tool_calls: Option<bool>` field resolved per turn from the active model's capability (`SamplerRuntimeConfig.parallel_tool_calls: Option<bool>`, **default `None` = field omitted** for compatibility with third-party gateways; set to `Some(..)` only when `/models` discovery or `config.toml` declares it explicitly; config overrides discovery) and encoded into Responses (`parallel_tool_calls`), Chat Completions (`parallel_tool_calls`), and Messages (`tool_choice.disable_parallel_tool_use`). Like `context_window` and `max_completion_tokens`, `parallel_tool_calls: Option<bool>` and `parallel_tool_calls_overridden: bool` live on `SamplerConfig` and `EndpointUpdate` (and flow through `RouteSnapshot`), resetting on model switch (`SamplerHandle::update_model`). During streaming, `ResponsesAccumulator` (`response.output_item.done`), `MessagesAccumulator` (`content_block_stop`), and `ChatCompletionsAccumulator` (tool index transition / `finish_reason: tool_calls`) emit `Delta::ToolDone` -> `SamplingEvent::ToolCallReady`. `drain_sample` forwards each ready tool call over an unbounded channel to a background `StreamToolDispatcher` task. **During streaming only the leading prefix of builtin side-effect-free read-only tools (`ToolOrigin::Builtin` with name `"read_file" | "grep" | "list_dir"`) are preflighted and spawned immediately**; once any non-early-eligible tool (`bash`, `kill_task`, `write_file`, `search_replace`, `todo_write`, subagent tools, or MCP tools) is encountered in a batch, that tool and all subsequent tools in the same batch are held until `finish_batch` (preserving read-after-write and rejection-skips-later-slots invariants). `SessionEvent::ToolFinished` (`coord.finish_once`) and `AGENTS.md` discovery (`discover_agents_md`) are deferred until `finish_batch` after `persist_sample_response` commits, ensuring a `MaxTokens`/error/cancel abort never taints session state or emits conflicting completion events. Finally the dispatcher reconciles by `call.id` and persists `ToolResult` items in slot order only after `persist_sample_response` commits the `Assistant` item.

**Tech Stack:** Rust, Tokio (`mpsc`, `spawn`, `CancellationToken`), `serde_json`, `wiremock` (for offline unit/integration tests). No new crates.

**Spec:** Derived from Codex (`codex-rs/core/src/session/turn.rs`, `codex-rs/core/src/client.rs`, `codex-rs/core/src/stream_events_utils.rs`) adapted to Tandrio's multi-backend protocol and session invariants.

## Global Constraints

- `ConversationRequest.parallel_tool_calls` is runtime-only (`#[serde(default, skip_serializing, skip_deserializing)]`) and must never be written to session JSONL files.
- When `req.tools.is_empty()` or `req.tool_choice == ToolChoice::None` (including compaction requests), encoders must omit `parallel_tool_calls` and `disable_parallel_tool_use`.
- Responses API and Chat Completions API write top-level `"parallel_tool_calls": true` or `false` when `req.parallel_tool_calls == Some(val)` and tools are active (`!req.tools.is_empty() && req.tool_choice == ToolChoice::Auto`). When `req.parallel_tool_calls == None`, omit `"parallel_tool_calls"`.
- Anthropic Messages API writes `"tool_choice": {"type": "auto", "disable_parallel_tool_use": true}` when `req.parallel_tool_calls == Some(false)` and `!req.tools.is_empty() && req.tool_choice == ToolChoice::Auto`. When `Some(true)` or `None`, keep existing behavior (omit `tool_choice` for `Auto`).
- Default is **omit** (`None`): no backend sends `parallel_tool_calls` unless the model explicitly declares it. `config.toml` `[[models]]` and `[[providers.models]]` accept optional `parallel_tool_calls = true | false` (highest priority). `/models` discovery parses `supports_parallel_tool_calls` or `parallel_tool_calls` (and camelCase variants) as a fallback when config is silent. `Some(false)` is the explicit "no parallel" negotiation.
- Stream-time dispatch only executes the leading prefix of builtin side-effect-free read-only tools (`ToolOrigin::Builtin` with name `"read_file" | "grep" | "list_dir"`) before the stream completes. Once a batch hits a non-early-eligible tool (mutating tools, subagent tools, MCP tools, `load_skill`, or `todo_write`), that tool and all subsequent tools in the batch are held (`hold_remaining = true`) until after `persist_sample_response`. Furthermore, `coord.finish_once` (`SessionEvent::ToolFinished`) and `ctx.bridge.discover_agents_md` are deferred to `finish_batch` so a `MaxTokens`/error/cancel abort can never taint session state or emit `ToolFinished(Succeeded)` before `fail_truncated_tool_calls`.
- Reconciliation in `finish_batch` matches by `call.id`: already-dispatched ids are reused (never re-executed); if the final call's arguments differ from the streamed version, keep the streamed version for already-running calls and `warn!`; all remaining ids are dispatched in final order. Result persistence order is always the final `tool_calls` order.
- Adding `Delta::ToolDone` / `SamplingEvent::ToolCallReady` must keep the workspace compiling in the same commit: clean up every exhaustive `match` (`rg "SamplingEvent::|Delta::" crates/`) in Task 3.
- Stream-time dispatch must never persist `ConversationItem::ToolResult` before `persist_sample_response` commits the parent `ConversationItem::Assistant`.
- `drain_sample` must never await user permission prompts or `todo_write` completion inline on the broadcast receiver loop; forwarding to `StreamToolDispatcher` must be non-blocking so `sampler_events` cannot lag (`SamplingError::Lagged`).
- If a stream terminates with `StopReason::MaxTokens`, `SamplingEvent::Error`, or cancellation before `persist_sample_response`, no speculative tool results may be persisted as normal executions; `StopReason::MaxTokens` must still produce the exact truncated error message via `fail_truncated_tool_calls` for all tool calls in the response.
- One cargo invocation per step, one test filter. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target`. `--offline`. Never `cargo test --workspace`.

## Review Focus

- **Truncated stream after an early `ToolCallReady` (`StopReason::MaxTokens`):** Model finishes tool #0 (read-only, dispatched early) and then hits `max_output_tokens` mid-way through tool #1; `turn.rs` must abort/discard the speculative read-only execution and run `fail_truncated_tool_calls` for the batch. A mutating tool #0 must never have started in this scenario (held until after persist).
- **Stream failure or cancellation mid-stream after `ToolCallReady`:** Tool #0 is dispatched on `ToolCallReady`, then SSE stream drops with a transport error or user presses Ctrl+C before `SamplingEvent::Completed`; `StreamToolDispatcher` must cancel and clean up in-flight tasks without persisting orphan `ToolResult` items to `ChatStateHandle`.
- **Slow permission prompt during streaming:** Tool #0 requires interactive user approval (`AwaitingPermission`) while the model continues streaming 2,000 deltas for tool #1; `drain_sample` must keep draining `sampler_events` without hitting `RecvError::Lagged`.
- **Duplicate or missing `ToolCallReady` reconciliation:** A scripted test or non-standard provider emits `SamplingEvent::Completed` with tool calls that were not preceded by `ToolCallReady` (or where `ToolCallReady` already dispatched indices `0..k`); `finish_batch` must match by slot index/id, reuse already-dispatched slots without double execution, and dispatch any remaining calls.
- **Compaction request with tools attached:** `compact.rs` attaches tool definitions for prompt-cache prefix sharing and sets `request.tool_choice = ToolChoice::None`; encoders must not emit `parallel_tool_calls` alongside `tool_choice: "none"`.

## File Map

| File | Responsibility |
| --- | --- |
| `crates/protocol/src/conversation.rs` | Add `parallel_tool_calls: Option<bool>` and `with_parallel_tool_calls` builder on `ConversationRequest` |
| `crates/protocol/src/conversation/responses.rs` | Encode `parallel_tool_calls` when tools are active |
| `crates/protocol/src/conversation/chat_completions.rs` | Encode `parallel_tool_calls` when tools are active |
| `crates/protocol/src/conversation/messages.rs` | Encode `tool_choice: {"type": "auto", "disable_parallel_tool_use": true}` when `parallel_tool_calls == Some(false)` |
| `crates/protocol/tests/responses.rs` | Wire encoding tests for `parallel_tool_calls` on Responses API |
| `crates/protocol/tests/chat_completions.rs` | Wire encoding tests for `parallel_tool_calls` on Chat Completions API |
| `crates/protocol/tests/messages.rs` | Wire encoding tests for `disable_parallel_tool_use` on Messages API |
| `crates/sampler/src/config.rs` | Add `parallel_tool_calls: Option<bool>` and `parallel_tool_calls_overridden: bool` (plus `with_parallel_tool_calls`) to `SamplerConfig` |
| `crates/sampler/src/models.rs` | Parse `supports_parallel_tool_calls` / `parallel_tool_calls` from `/models` discovery and apply to `SamplerConfig` when not overridden |
| `crates/sampler/src/handle.rs` | Track `parallel_tool_calls: Option<bool>` in `SamplerRuntimeConfig` and `EndpointUpdate`; reset on `update_model`; expose getter/setter on `SamplerHandle` |
| `crates/sampler/src/actor.rs` | Merge discovered `parallel_tool_calls` in `merge_discovered_windows` / `sync_runtime` unless overridden; emit `SamplingEvent::ToolCallReady` on `Delta::ToolDone` |
| `crates/shell/src/session/mod.rs` | Add `parallel_tool_calls: Option<bool>` to `RouteSnapshot` |
| `crates/shell/src/session/route_bind.rs` | Propagate `parallel_tool_calls` in `EndpointUpdate` on route switch |
| `crates/tandrio/src/config.rs` | Parse optional `parallel_tool_calls` per model in `config.toml` (`ModelCapabilities`, `ModelFileEntry`, `ModelCatalogEntry`) |
| `crates/tandrio/src/lib.rs` | Propagate `parallel_tool_calls` from `ModelCapabilities` / `ModelCatalogEntry` into `RouteSnapshot` and startup `SamplerConfig` |
| `crates/tandrio/src/subagent_resolve.rs` | Propagate `parallel_tool_calls` in subagent `PersistedRouteSettings` / `RouteSnapshot` |
| `crates/sampler/src/lib.rs` | Re-export `Delta` at `sampler::Delta` for SSE integration tests |
| `crates/sampler/src/stream/mod.rs` | Add `Delta::ToolDone { index: u32, call: ToolCall }` and `AccumTool::to_tool_call(&self)` |
| `crates/sampler/src/events.rs` | Add `SamplingEvent::ToolCallReady { request_id: String, tool_index: u32, call: ToolCall }` |
| `crates/sampler/src/scripted.rs` | Bind `request_id` on `SamplingEvent::ToolCallReady`; add `ScriptedResponse::PrefixGated` |
| `crates/sampler/src/stream/responses.rs` | Emit `Delta::ToolDone` on `response.output_item.done` for `function_call` items and backfill `arguments` from `self.tools[slot]` |
| `crates/sampler/src/stream/messages.rs` | Emit `Delta::ToolDone` on `content_block_stop` for `BlockKind::Tool` blocks and unify `into_response` to use `tool.to_tool_call()` |
| `crates/sampler/src/stream/chat_completions.rs` | Emit `Delta::ToolDone` on tool `index` advance and `finish_reason: "tool_calls" \| "function_call"` |
| `crates/shell/src/session/tool_calls.rs` | Implement `StreamToolDispatcher` for non-blocking stream-time preflight & `tokio::spawn` execution of leading builtin read-only tools with completion reconciliation |
| `crates/shell/src/session/turn.rs` | Stamp `parallel_tool_calls`, feed `SamplingEvent::ToolCallReady` into `StreamToolDispatcher` inside `drain_sample`, `abort_discard` on all early exits, and finalize after `persist_sample_response` |
| `crates/shell/src/session/compact.rs` | Pass `None` for stream tool dispatch context in compaction's `drain_sample` call |
| `crates/tandrio/src/tui/turn_status.rs` | Preserve `writing_tool_names` for higher tool indices when an earlier tool starts running |

---

### Task 1: Protocol Request & Multi-Backend Wire Encoding for `parallel_tool_calls`

**Files:**
- Modify: `crates/protocol/src/conversation.rs:375-427`
- Modify: `crates/protocol/src/conversation/responses.rs:143-158`
- Modify: `crates/protocol/src/conversation/chat_completions.rs:37-54`
- Modify: `crates/protocol/src/conversation/messages.rs:130-144`
- Test: `crates/protocol/tests/responses.rs`
- Test: `crates/protocol/tests/chat_completions.rs`
- Test: `crates/protocol/tests/messages.rs`

**Interfaces:**
- Consumes: nothing
- Produces:
  - `ConversationRequest.parallel_tool_calls: Option<bool>` (defaults to `None` in `ConversationRequest::new`)
  - `ConversationRequest::with_parallel_tool_calls(self, parallel: bool) -> Self`

- [ ] **Step 1: Write the failing protocol encoding tests**

Add to `crates/protocol/tests/responses.rs`:
```rust
#[test]
fn parallel_tool_calls_encoded_only_when_set_and_tools_active() {
    let mut req = sample_req("{}", "").with_parallel_tool_calls(true);
    let body = encode_responses(&req).unwrap();
    assert_eq!(body["parallel_tool_calls"], serde_json::json!(true));

    req.parallel_tool_calls = Some(false);
    let body = encode_responses(&req).unwrap();
    assert_eq!(body["parallel_tool_calls"], serde_json::json!(false));

    req.tool_choice = ToolChoice::None;
    let body = encode_responses(&req).unwrap();
    assert!(body.get("parallel_tool_calls").is_none());
}
```

Add to `crates/protocol/tests/chat_completions.rs`:
```rust
#[test]
fn parallel_tool_calls_encoded_only_when_set_and_tools_active() {
    let mut req = sample_req("{}").with_parallel_tool_calls(true);
    let body = encode_chat_completions(&req).unwrap();
    assert_eq!(body["parallel_tool_calls"], serde_json::json!(true));

    req.tool_choice = ToolChoice::None;
    let body = encode_chat_completions(&req).unwrap();
    assert!(body.get("parallel_tool_calls").is_none());
}
```

Add to `crates/protocol/tests/messages.rs`:
```rust
#[test]
fn parallel_tool_calls_false_sets_disable_parallel_tool_use_in_messages() {
    let mut req = make_req(
        "claude-sonnet-4-5",
        vec![ConversationItem::user("hi")],
        vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({"type": "object"}),
        }],
    )
    .with_parallel_tool_calls(false);
    let body = encode_messages(&req).unwrap();
    assert_eq!(
        body["tool_choice"],
        serde_json::json!({"type": "auto", "disable_parallel_tool_use": true})
    );

    req.parallel_tool_calls = Some(true);
    let body = encode_messages(&req).unwrap();
    assert!(body.get("tool_choice").is_none());

    req.parallel_tool_calls = Some(false);
    req.tool_choice = ToolChoice::None;
    let body = encode_messages(&req).unwrap();
    assert_eq!(body["tool_choice"], serde_json::json!({"type": "none"}));
}
```

- [ ] **Step 2: Run the protocol tests to verify they fail**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol --offline -- parallel_tool_calls`
Expected: FAIL with `no method named with_parallel_tool_calls found for struct ConversationRequest`

- [ ] **Step 3: Implement `parallel_tool_calls` in `ConversationRequest` and the three encoders**

In `crates/protocol/src/conversation.rs`, add `#[serde(default, skip_serializing, skip_deserializing)] pub parallel_tool_calls: Option<bool>` to `ConversationRequest`, initialize to `None` in `ConversationRequest::new`, and add `pub fn with_parallel_tool_calls(mut self, parallel: bool) -> Self`.
In `crates/protocol/src/conversation/responses.rs` and `crates/protocol/src/conversation/chat_completions.rs`, inside `if !req.tools.is_empty()`, when `req.tool_choice != ToolChoice::None`, if `let Some(parallel) = req.parallel_tool_calls`, set `body["parallel_tool_calls"] = json!(parallel);`.
In `crates/protocol/src/conversation/messages.rs`, inside `if !req.tools.is_empty()`, when `req.tool_choice == ToolChoice::None` keep `body["tool_choice"] = json!({"type": "none"})`, else if `req.parallel_tool_calls == Some(false)` set `body["tool_choice"] = json!({"type": "auto", "disable_parallel_tool_use": true})`.

- [ ] **Step 4: Run the protocol tests to verify they pass**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol --offline -- parallel_tool_calls`
Expected: PASS (3 tests passing)

- [ ] **Step 5: Commit**

```bash
git add crates/protocol/src/conversation.rs crates/protocol/src/conversation/responses.rs crates/protocol/src/conversation/chat_completions.rs crates/protocol/src/conversation/messages.rs crates/protocol/tests/responses.rs crates/protocol/tests/chat_completions.rs crates/protocol/tests/messages.rs
git commit -m "feat(protocol): encode parallel_tool_calls across API backends"
```

---

### Task 2: Model Capability Discovery & Runtime Negotiation in Sampler and Config

**Files:**
- Modify: `crates/sampler/src/config.rs:12-90`
- Modify: `crates/sampler/src/models.rs:17-54,107-178`
- Modify: `crates/sampler/src/handle.rs:29-145,158-174,311-395`
- Modify: `crates/sampler/src/actor.rs:227-299`
- Modify: `crates/sampler/src/scripted.rs:212-227`
- Modify: `crates/shell/src/session/mod.rs:140-157`
- Modify: `crates/shell/src/session/route_bind.rs:19-66`
- Modify: `crates/tandrio/src/config.rs:196-212,399-413,1140-1215,2446-2500`
- Modify: `crates/tandrio/src/lib.rs:229-310`
- Modify: `crates/tandrio/src/subagent_resolve.rs:30-85`
- Test: `crates/sampler/src/models.rs` `mod tests`

**Interfaces:**
- Consumes: `ConversationRequest.parallel_tool_calls` from Task 1
- Produces:
  - `SamplerConfig.parallel_tool_calls: Option<bool>` (default `None`), `SamplerConfig.parallel_tool_calls_overridden: bool` (default `false`), and `SamplerConfig::with_parallel_tool_calls(self, value: Option<bool>) -> Self`
  - `EndpointUpdate.parallel_tool_calls: Option<bool>` and `EndpointUpdate.parallel_tool_calls_overridden: bool` (plus `with_parallel_tool_calls(self, value: Option<bool>) -> Self`)
  - `SamplerHandle::parallel_tool_calls(&self) -> Option<bool>` (defaults to `None` = omit)
  - `SamplerHandle::set_parallel_tool_calls(&self, value: Option<bool>)`
  - `ModelCapabilities.supports_parallel_tool_calls: Option<bool>` in `crates/sampler/src/models.rs`
  - `RouteSnapshot.parallel_tool_calls: Option<bool>` in `crates/shell/src/session/mod.rs`
  - Resolution rule (single source of truth, no actor clamp): `config.toml` value if present (`parallel_tool_calls_overridden = value.is_some()`), else `/models` discovered value, else `None`. On `SamplerHandle::update_model`, reset `parallel_tool_calls = None` and `parallel_tool_calls_overridden = false` so the new model does not inherit the previous model's setting. Shell stamps `request.parallel_tool_calls = ctx.sampler.parallel_tool_calls()`.

- [ ] **Step 1: Write the failing test in `crates/sampler/src/models.rs`**

```rust
#[tokio::test]
async fn discovery_parses_supports_parallel_tool_calls() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "Qwen/Qwen3-32B",
                "context_window": 128000,
                "supports_parallel_tool_calls": false
            }]
        })))
        .mount(&server)
        .await;

    let cfg = config(&server);
    let caps = fetch_model_capabilities(&cfg, &reqwest::Client::new())
        .await
        .expect("capabilities");
    assert_eq!(caps.supports_parallel_tool_calls, Some(false));
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline -- discovery_parses_supports_parallel_tool_calls`
Expected: FAIL with `no field supports_parallel_tool_calls on type ModelCapabilities`

- [ ] **Step 3: Implement `supports_parallel_tool_calls` discovery, runtime state, and `config.toml` model field**

1. In `crates/sampler/src/config.rs`, add `pub parallel_tool_calls: Option<bool>` (default `None`) and `pub parallel_tool_calls_overridden: bool` (default `false`) to `SamplerConfig`, plus `pub fn with_parallel_tool_calls(mut self, parallel: Option<bool>) -> Self` which sets `self.parallel_tool_calls = parallel; self.parallel_tool_calls_overridden = parallel.is_some();`.
2. In `crates/sampler/src/models.rs`:
   - Add `pub(crate) supports_parallel_tool_calls: Option<bool>` to `ModelCapabilities` and parse boolean keys `&["supports_parallel_tool_calls", "supportsParallelToolCalls", "parallel_tool_calls", "parallelToolCalls"]` from `object` or `metadata`.
   - Update the early-return guard in `apply_discovered_model_capabilities_with_client` to `if config.context_window_overridden && config.max_completion_tokens_overridden && config.parallel_tool_calls_overridden { return; }`.
   - In `parse_model_capabilities`, return `None` only when `context_window.is_none() && max_completion_tokens.is_none() && supports_parallel_tool_calls.is_none()`.
   - In `apply_discovered_model_capabilities_with_client`, when `!config.parallel_tool_calls_overridden`, apply `if let Some(parallel) = caps.supports_parallel_tool_calls { config.parallel_tool_calls = Some(parallel); }`.
3. In `crates/sampler/src/handle.rs` and `crates/sampler/src/actor.rs`:
   - Add `pub parallel_tool_calls: Option<bool>` (default `None`) to `SamplerRuntimeConfig`, plus `parallel_tool_calls()` / `set_parallel_tool_calls()` on `SamplerHandle`.
   - Add `pub parallel_tool_calls: Option<bool>` and `pub parallel_tool_calls_overridden: bool` (and `with_parallel_tool_calls(mut self, parallel: Option<bool>) -> Self`) to `EndpointUpdate` (`from_config` copies both from `SamplerConfig`). In `SamplerHandle::update_model`, reset `update.parallel_tool_calls = None; update.parallel_tool_calls_overridden = false;`.
   - In `actor.rs`: update `maybe_spawn_rediscovery` early-return guard to include `&& config.parallel_tool_calls_overridden`; in `merge_discovered_windows`, merge `discovered.parallel_tool_calls` into `current.parallel_tool_calls` when `!current.parallel_tool_calls_overridden`; in `sync_runtime`, copy `config.parallel_tool_calls` into `rt.parallel_tool_calls`.
   - In `scripted.rs`, set `config.parallel_tool_calls_overridden = true;` alongside `context_window_overridden = true` so scripted tests never trigger background HTTP discovery.
   - Add unit tests in `models.rs` / `handle.rs`: default is `None`; discovery `false` -> `Some(false)`; config override `Some(true)` + discovery `false` -> `Some(true)`.
4. In `crates/tandrio/src/config.rs`, `crates/tandrio/src/lib.rs`, `crates/tandrio/src/subagent_resolve.rs`, `crates/shell/src/session/mod.rs`, and `crates/shell/src/session/route_bind.rs`:
   - Add `#[serde(default)] pub parallel_tool_calls: Option<bool>` to `ModelCapabilities`, `ModelFileEntry`, and `ModelCatalogEntry` in `crates/tandrio/src/config.rs`.
   - Add `pub parallel_tool_calls: Option<bool>` to `RouteSnapshot` (`crates/shell/src/session/mod.rs`), pass it through `route_bind::ack_snapshot` via `.with_parallel_tool_calls(snapshot.parallel_tool_calls)`, and populate it in `crates/tandrio/src/lib.rs` (`route_snapshot_for_model`, `catalog_route_snapshot`, `startup_route_from_config`, `run`) and `crates/tandrio/src/subagent_resolve.rs`.
   - Add a config parse test in `crates/tandrio/src/config.rs` `mod tests`.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline -- discovery_parses_supports_parallel_tool_calls`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/sampler/src/config.rs crates/sampler/src/models.rs crates/sampler/src/handle.rs crates/sampler/src/actor.rs crates/sampler/src/scripted.rs crates/shell/src/session/mod.rs crates/shell/src/session/route_bind.rs crates/tandrio/src/config.rs crates/tandrio/src/lib.rs crates/tandrio/src/subagent_resolve.rs
git commit -m "feat(sampler): negotiate parallel_tool_calls via discovery and config"
```

---

### Task 3: Emit `Delta::ToolDone` and `SamplingEvent::ToolCallReady` Across Stream Accumulators

**Files:**
- Modify: `crates/sampler/src/lib.rs:30`
- Modify: `crates/sampler/src/stream/mod.rs:52-62,90-106`
- Modify: `crates/sampler/src/events.rs:4-38`
- Modify: `crates/sampler/src/actor.rs:940-985`
- Modify: `crates/sampler/src/scripted.rs:280-325`
- Modify: `crates/sampler/src/stream/responses.rs:290-305,550-575`
- Modify: `crates/sampler/src/stream/messages.rs:330-350,400-415`
- Modify: `crates/sampler/src/stream/chat_completions.rs:13-25,84-160`
- Test: `crates/sampler/tests/responses_sse.rs`
- Test: `crates/sampler/tests/messages_sse.rs`
- Test: `crates/sampler/tests/chat_completions_sse.rs`
- Modify (match arms only, found via `rg`): any `crates/shell/**` / `crates/tandrio/**` file with an exhaustive `match` on `SamplingEvent`/`Delta`

**Interfaces:**
- Consumes: `ToolCall`, `pack_responses_tool_id` from `protocol`
- Produces:
  - `Delta::ToolDone { index: u32, call: ToolCall }` in `crates/sampler/src/stream/mod.rs` (re-exported as `sampler::Delta` in `crates/sampler/src/lib.rs`)
  - `SamplingEvent::ToolCallReady { request_id: String, tool_index: u32, call: ToolCall }` in `crates/sampler/src/events.rs`

- [ ] **Step 1: Write the failing stream accumulator tests for early `ToolCallReady`**

Add to `crates/sampler/tests/responses_sse.rs`:
```rust
#[test]
fn emits_tool_call_ready_on_output_item_done_before_response_completed() {
    let mut acc = sampler::ResponsesAccumulator::new(
        ProviderScope::new(ApiBackend::Responses, "openai", "gpt-5"),
    );
    let done_raw = r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read_file","arguments":"{\"target_file\":\"a.rs\"}"}}"#;
    let done_val: serde_json::Value = serde_json::from_str(done_raw).unwrap();
    let deltas = acc.apply("response.output_item.done", &done_val, done_raw).unwrap();
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        sampler::Delta::ToolDone { index, call } => {
            assert_eq!(*index, 0);
            assert_eq!(call.name, "read_file");
            assert_eq!(call.arguments, r#"{"target_file":"a.rs"}"#);
        }
        other => panic!("expected ToolDone, got {:?}", other),
    }
    assert!(!acc.completed, "stream must still be open when ToolDone fires");
}
```

Add to `crates/sampler/tests/messages_sse.rs`:
```rust
#[test]
fn emits_tool_done_on_content_block_stop_before_message_stop() {
    let mut acc = sampler::MessagesAccumulator::new(
        ProviderScope::new(ApiBackend::Messages, "anthropic", "claude"),
    );
    acc.apply(
        "content_block_start",
        &serde_json::json!({"index": 0, "content_block": {"type": "tool_use", "id": "tu_1", "name": "list_dir"}}),
    ).unwrap();
    acc.apply(
        "content_block_delta",
        &serde_json::json!({"index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"target_directory\":\".\"}"}}),
    ).unwrap();
    let deltas = acc.apply(
        "content_block_stop",
        &serde_json::json!({"index": 0}),
    ).unwrap();
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        sampler::Delta::ToolDone { index, call } => {
            assert_eq!(*index, 0);
            assert_eq!(call.id, "tu_1");
            assert_eq!(call.name, "list_dir");
            assert_eq!(call.arguments, r#"{"target_directory":"."}"#);
        }
        other => panic!("expected ToolDone, got {:?}", other),
    }
    assert!(!acc.stopped);
}
```

Add to `crates/sampler/tests/chat_completions_sse.rs`:
```rust
#[test]
fn emits_tool_done_when_next_tool_index_starts_and_on_finish_reason() {
    let mut acc = sampler::ChatCompletionsAccumulator::new(
        ProviderScope::new(ApiBackend::ChatCompletions, "openai", "gpt-4o"),
    );
    let d0 = acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "read_file", "arguments": "{\"target_file\":\"a\"}"}}]}}]
    }));
    assert!(d0.iter().all(|d| !matches!(d, sampler::Delta::ToolDone { .. })));

    let d1 = acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"tool_calls": [{"index": 1, "id": "c2", "function": {"name": "read_file", "arguments": "{\"target_file\":\"b\"}"}}]}}]
    }));
    assert!(d1.iter().any(|d| matches!(d, sampler::Delta::ToolDone { index: 0, call } if call.id == "c1")));

    let d2 = acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {}, "finish_reason": "tool_calls"}]
    }));
    assert!(d2.iter().any(|d| matches!(d, sampler::Delta::ToolDone { index: 1, call } if call.id == "c2")));
}
```

- [ ] **Step 2: Run the accumulator tests to verify they fail**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline --test responses_sse -- emits_tool_call_ready_on_output_item_done_before_response_completed`
Expected: FAIL with `no variant or associated item named ToolDone found for enum Delta`

- [ ] **Step 3: Implement `Delta::ToolDone` and `SamplingEvent::ToolCallReady` across `sampler`**

1. Add `#[derive(Debug, Clone, PartialEq, Eq)]` to `Delta` in `crates/sampler/src/stream/mod.rs` and add `ToolDone { index: u32, call: ToolCall }`. Re-export `Delta` in `crates/sampler/src/lib.rs`. Add `pub fn to_tool_call(&self) -> ToolCall` on `AccumTool` with the exact same `ToolCall` construction as `into_tool_call(self)`.
2. Add `ToolCallReady { request_id: String, tool_index: u32, call: ToolCall }` to `SamplingEvent` in `crates/sampler/src/events.rs`, forward it in `crates/sampler/src/actor.rs` (`apply_sse`), and bind `request_id` in `crates/sampler/src/scripted.rs`.
3. In `ResponsesAccumulator::apply_at` (`"response.output_item.done"`), when `captured.value["type"].as_str() == Some("function_call")`:
   - If `captured.value["arguments"].as_str().unwrap_or("").is_empty()` and `self.index_map.get(&index).and_then(|&s| self.tools.get(s))` has non-empty `arguments`, write that `arguments` string back into `captured.value["arguments"]` before pushing `captured` into `self.done_items` (so both `Delta::ToolDone` and the `done_items` fallback in `into_response` share identical arguments).
   - Construct `ToolCall` with `id = pack_responses_tool_id(call_id, item_id)` (falling back to `self.tools[slot]` for `call_id`, `item_id`, `name`, `arguments` if omitted in `captured.value`). If `!call.id.is_empty() && !call.name.is_empty()`, return `Ok(vec![Delta::ToolDone { index, call }])`.
4. In `MessagesAccumulator`:
   - In `apply_at` (`"content_block_stop"`), when `self.blocks.get(&index)` is `Some(BlockKind::Tool(slot))` and `!self.tools[slot].id.is_empty() && !self.tools[slot].name.is_empty()`, emit `Delta::ToolDone { index, call: self.tools[slot].to_tool_call() }`.
   - In `into_response` (`crates/sampler/src/stream/messages.rs:404`), replace the inline `ToolCall { .. }` construction with `tool.to_tool_call()` so `ToolCallReady` and `Completed` are guaranteed 100% identical.
5. In `ChatCompletionsAccumulator`, add `pub emitted_tool_done: usize`. When a chunk references `tool_calls` with `index as usize > self.emitted_tool_done`, emit `Delta::ToolDone` for `self.emitted_tool_done..index as usize`. When `finish_reason` is `"tool_calls" | "function_call"`, emit `Delta::ToolDone` for `self.emitted_tool_done..self.tools.len()`. Do not emit `Delta::ToolDone` on `"length"`. **Guard:** on index advance, only emit for a previous tool slot if `!tool.id.is_empty() && !tool.name.is_empty()` and `serde_json::from_str::<serde_json::Value>(&tool.arguments).is_ok()`; otherwise defer to the `finish_reason` flush.
6. Keep the workspace compiling: run `rg "SamplingEvent::|Delta::" crates/` and add arms (or `_ =>`) for the new variants in every exhaustive `match` in `shell` and `tandrio` (TUI). Shell ignores `ToolCallReady` until Task 4b.

- [ ] **Step 4: Run the accumulator tests across all three protocols to verify they pass**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline -- emits_tool_`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/sampler/src/lib.rs crates/sampler/src/stream/mod.rs crates/sampler/src/events.rs crates/sampler/src/actor.rs crates/sampler/src/scripted.rs crates/sampler/src/stream/responses.rs crates/sampler/src/stream/messages.rs crates/sampler/src/stream/chat_completions.rs crates/sampler/tests/responses_sse.rs crates/sampler/tests/messages_sse.rs crates/sampler/tests/chat_completions_sse.rs
# plus any shell/tandrio files touched for match arms (explicit paths from rg)
git commit -m "feat(sampler): emit ToolCallReady when individual tool calls complete in stream"
```

---
### Task 4a: Extract `StreamToolDispatcher` (behavior-preserving refactor)

**Files:**
- Modify: `crates/shell/src/session/tool_calls.rs` (around `execute_tool_calls`, ~298-443, and `execute_prepared`, ~895-906)
- Test: existing unit tests in `tool_calls.rs` and `crates/shell/tests/turn_loop.rs` (no new behavior)

**Interfaces:**
- Produces `pub struct StreamToolDispatcher` (constructed once per batch with `ctx`, `cancel`, `tools` stored internally — later methods do NOT re-take them):
  - `pub fn new(ctx: &TurnCtx, cancel: &CancellationToken, tools: &tools::ToolSnapshot) -> Self`
  - `pub fn push(&mut self, call: ToolCall)` — non-blocking; ignores duplicate `call.id`; repairs args via `repaired_tool_arguments`; checks if the tool is early-eligible (`!self.hold_remaining` and the registered tool is `ToolOrigin::Builtin` with `name` in `["read_file", "grep", "list_dir"]`). If early-eligible, sends `(slot, call)` to the background worker for sequential preflight (`emit_prepared` + `preflight_one`) and `tokio::spawn(execute_prepared)`; otherwise sets `self.hold_remaining = true` and queues the call to be held until `finish_batch` (preserving read-after-write and rejection-skips-later-slots invariants).
  - `pub async fn finish_batch(self, final_calls: Vec<ToolCall>) -> ToolBatch` — awaits the worker, runs `restore_agents_md_history(&ctx).await`, reconciles `final_calls` by `call.id` (reuses already-dispatched slots without re-execution; warns on argument mismatch and keeps the streamed version), dispatches held + missing calls in final slot order (checking if an earlier early-dispatched slot returned `Preflight::Rejected`, in which case subsequent slots are marked `Skipped` with `skipped_after_rejection_message`), awaits all in-flight completions, emits `coord.finish_once` (`SessionEvent::ToolFinished`), discovers `AGENTS.md` in `persist_slots`, and persists `ToolResult` items in `final_calls` order.
  - `pub async fn abort_discard(self)` — cancels `batch_cancel` (child token), aborts the worker and any in-flight tool tasks, drops buffered completions without calling `coord.finish_once` or `discover_agents_md`, and persists nothing.
  - `pub fn was_prepared(&self, call_id: &str) -> bool` (or pass prepared IDs to `fail_truncated_tool_calls` so `fail_truncated_tool_calls` does not emit a duplicate `SessionEvent::ToolCallPrepared` for a call that already emitted `ToolCallPrepared` during streaming).
- Move `ctx.bridge.discover_agents_md(&path)` out of `execute_prepared` (`tool_calls.rs:899-903`) and into `persist_slots` (after `restore_agents_md_history` in `finish_batch`) so speculative execution during streaming never mutates `ToolBridge`'s `AGENTS.md` state if the stream is later aborted or truncated.
- `execute_tool_calls` becomes: `new` → `push` each → `finish_batch`.

- [ ] **Step 1:** Run baseline: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --lib -- tool_calls` and record pass.
- [ ] **Step 2:** Extract `StreamToolDispatcher` in `crates/shell/src/session/tool_calls.rs`:
  - Worker task receives early-eligible `(slot, ToolCall)` over `mpsc::UnboundedReceiver`, emits `emit_prepared`, runs `preflight_one` sequentially in slot order (stopping further early preflights if a slot returns `Preflight::Rejected`), spawns `execute_prepared` for `Preflight::Run`, and sends `Completion` to `done_tx` (deferring `coord.finish_once` to `finish_batch`).
  - `todo_write`, mutating tools (`bash`, `kill_task`, `write_file`, `search_replace`), subagent tools, `load_skill`, and MCP tools are held (`hold_remaining = true`) and only preflighted/executed inside `finish_batch`.
- [ ] **Step 3:** Re-run Step 1's command and `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test turn_loop` (one filter at a time if too slow: `-- truncated_tool_batch_does_not_execute_valid_calls`, then others). Expected: all PASS, unchanged behavior (`two_slow_auto_allow_reads_overlap`, `same_path_mutations_do_not_interleave`, `bash_does_not_overlap_file_mutation`, cancel tests).
- [ ] **Step 4: Commit**

```bash
git add crates/shell/src/session/tool_calls.rs
git commit -m "refactor(shell): extract StreamToolDispatcher from execute_tool_calls"
```

---

### Task 4b: Wire Stream-Time Dispatch into the Turn Loop

**Files:**
- Modify: `crates/shell/src/session/turn.rs:451-455,720-895`
- Modify: `crates/shell/src/session/compact.rs:400`
- Modify: `crates/sampler/src/scripted.rs` (prefix-gated variant, see Step 1)
- Modify: `crates/tandrio/src/tui/turn_status.rs:146-160`
- Test: `crates/shell/tests/turn_loop.rs`

**Interfaces:**
- Consumes: `SamplingEvent::ToolCallReady` (Task 3), `SamplerHandle::parallel_tool_calls()` (Task 2), `ConversationRequest.parallel_tool_calls` (Task 1), `StreamToolDispatcher` (Task 4a)
- Produces: `pub(crate) fn stamp_parallel_tool_calls(request: &mut ConversationRequest, ctx: &TurnCtx)` in `turn.rs` (sets `request.parallel_tool_calls = ctx.sampler.parallel_tool_calls()`, skipped for compaction requests).

- [ ] **Step 1: Verify and extend the scripted sampler first.** Read `crates/sampler/src/scripted.rs:246-275`. Add `ScriptedResponse::PrefixGated { prefix: Vec<SamplingEvent>, started: Arc<Notify>, release: Arc<Notify>, suffix: Vec<SamplingEvent> }` which sends `prefix`, then `started.notify_one()`, awaits `release.notified()`, then sends `suffix`. Bind `request_id` for `ToolCallReady` in `bind_request_id`.

- [ ] **Step 2: Write the failing tests in `crates/shell/tests/turn_loop.rs`** (adapt helper names after Step 1):

```rust
// A: read-only tool runs while stream is still open (observed via ToolStarted session event);
//    request carries the stamped value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_time_read_only_tool_runs_before_response_completed() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let c1 = tool_call("c1", "read_file", r#"{"target_file":"README"}"#);
    // PrefixGated: prefix = [StreamStarted, ToolCallReady(c1)], suffix = [Completed(assistant("", [c1]))]
    // Subscribe to session events; after `started.notified()`, assert a ToolStarted for "c1"
    // arrives within 2s BEFORE calling release.notify_one(); then finish and assert
    // TurnOutcome::Completed { final_text: "done" } and exactly one ToolResult for c1.
}

// B: mutating tool is held until after Completed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_time_mutating_tool_is_held_until_stream_completes() {
    // Same gating, c1 = bash `printf X > early.txt`.
    // After `started.notified()`, sleep 300ms and assert early.txt does NOT exist;
    // after release, assert the turn completes and early.txt exists.
}

// C: truncation after an early read-only dispatch executes nothing as a normal result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_time_tool_call_aborts_cleanly_on_max_tokens_truncation() {
    // events: StreamStarted, ToolCallReady(c1 read_file), Completed{assistant("", [c1, c2 truncated]), MaxTokens}
    // Expect TurnOutcome::Completed{"recovered"}; exactly 2 ToolResults, both containing "was not executed".
}

// D: stream error / cancel after ToolCallReady persists no orphan ToolResult.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_time_cancel_after_tool_call_ready_persists_no_orphan_result() {
    // PrefixGated with ToolCallReady(c1 slow read-only tool or gated), cancel the turn while gated;
    // assert chat.items() contains no ToolResult for c1.
}

// E: reconciliation: Completed contains calls never announced via ToolCallReady, plus a duplicate ToolCallReady.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_time_reconcile_by_id_does_not_double_execute() {
    // events: ToolCallReady(c1), ToolCallReady(c1) again, Completed{assistant("", [c1, c2])}
    // with c1,c2 both read_file; assert exactly 2 ToolResults in order [c1, c2] and c1 executed once
    // (count via ToolStarted events).
}

// F: permission prompt does not stall draining: ToolCallReady(c1 needing permission) followed by
//    a long run of ToolCallDelta events; assert the turn does not fail with SamplingError::Lagged.
```

- [ ] **Step 3: Run to verify failure:** `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test turn_loop -- stream_time_read_only_tool_runs_before_response_completed` → FAIL (tool only starts after Completed).

- [ ] **Step 4: Implement in `turn.rs`, `compact.rs`, and `turn_status.rs`:**
  - Add `stamp_parallel_tool_calls(&mut req, &ctx)` right after `stamp_reasoning(&mut req, &ctx)`, before `submit_with_token_estimate(...)`.
  - Pass `Option<(&ExecEnv, &mut Option<StreamToolDispatcher>)>` into `drain_sample` (passing `None` from `compact.rs:400` and `Some((exec, &mut stream_dispatcher))` from `turn.rs`).
  - Inside `drain_sample`:
    - On `SamplingEvent::ToolCallReady { call, .. }`, lazily create `StreamToolDispatcher::new(ctx, cancel, &exec.tools)` and call `dispatcher.push(call)` (non-blocking).
    - On `SamplingEvent::Retrying`, if `let Some(d) = dispatcher.take()`, call `d.abort_discard().await` so a retry attempt starts with a clean slate.
  - On **every** non-tool-execution path after `drain_sample` (`SampleOut::Error`, `SampleOut::Outcome`, `validate_provider_state_limits` error, `reported_overflow_input` hard-compaction path, `response.items.is_empty()`, `persist_sample_response` error, `tool_calls.is_empty()`, and `StopReason::MaxTokens`), take `stream_dispatcher` if `Some` and call `d.abort_discard().await` (for `StopReason::MaxTokens`, pass the already-prepared call IDs into `fail_truncated_tool_calls` so `ToolCallPrepared` is not emitted twice).
  - Otherwise, after `persist_sample_response(&ctx, sample_anchor, response).await` succeeds: take `stream_dispatcher` (or create a fresh `StreamToolDispatcher::new` if `None`) and call `dispatcher.finish_batch(tool_calls).await`.
  - `turn_status.rs`: in `ToolCallPrepared` / `ToolStarted` keep `writing_tool_names` intact (cleared only on `StreamStarted` and `clear()`).

- [ ] **Step 5: Run tests (one filter per invocation):**
  - `... --test turn_loop -- stream_time_` → PASS (A–F)
  - `... --test turn_loop -- truncated_tool_batch_does_not_execute_valid_calls` → PASS
  - `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --lib -- tool_calls` → PASS
  - `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline --lib -- turn_status` → PASS

- [ ] **Step 6: Commit**

```bash
git add crates/sampler/src/scripted.rs crates/shell/src/session/turn.rs crates/shell/src/session/compact.rs crates/tandrio/src/tui/turn_status.rs crates/shell/tests/turn_loop.rs
git commit -m "feat(shell): dispatch read-only tool calls on stream ToolCallReady"
```
