# Providers and `/effort` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let `config.toml` register more than one provider, give each model a context window, max output, input modalities, and a thinking map, and let `/model` and `/effort` change the current session.

**Architecture:** `config.rs` parses providers into a catalog and resolves a startup route. The route name (`xai`, `default`) is what the UI and JSONL store. `ProviderScope.provider_id` stays the existing endpoint fingerprint, so a new `base_url` under the same name does not replay old reasoning. Sampler switches are acknowledged. A route row is persisted before the sampler changes. JSONL schema v3 is written only for a file that contains a route; the usage sidecar stays at schema 2. Shell keeps a `RouteSnapshot` list so it can rebind without importing `nanobuild` config. `/new` and `/clear` copy the live snapshot, not the `SamplerConfig` captured at process start. Image omission happens on one request snapshot that budget, compaction, and encoding all share.

**Tech Stack:** Rust, existing `toml` / `toml_edit`, `serde_json`, ratatui overlays. No new crates. No live provider calls in `cargo test`.

**Spec:** [2026-09-28-providers-and-effort-design.md](../specs/2026-09-28-providers-and-effort-design.md). Read it before coding. It is the behavior source of truth. On a conflict, the spec wins and this plan is updated before more code.

## Global Constraints

- Thinking levels, in order: `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. A missing map key is not offered. Do not treat a missing key as a provider default. Do not remember the last effort per model. Switching models uses that model's `thinking_level`, else `default_thinking_level` (`medium` when unset), then clamps. Clamp walks forward from the requested level, then backward. Clamping does not toast.
- Route name and replay scope stay separate. JSONL `route.provider` and the footer use the configured id. `ProviderScope.provider_id` is `endpoint-` plus the first 8 bytes of SHA-256 over `backend`, a newline, and the base URL with userinfo, query, and fragment removed. Never pass the route name as `derive_provider_scope`'s explicit id on a live request.
- Chat Completions writes top-level `reasoning_effort`. Responses writes `reasoning.effort`. Both send the map string as-is, including `none`. Messages with a non-`off` level sends `thinking: {"type":"adaptive","display":"summarized"}` and `output_config.effort` set to the map string. Messages `off` sends only `thinking: {"type":"disabled"}`. `reasoning = false` omits both Messages fields. No token budget. No `block_binding`.
- Image placeholders, exact: `(image omitted: model does not support images)` and `(tool image omitted: model does not support images)`. Toast once per user turn: `images omitted for this model`, kind Info. A compaction retry of that same turn does not toast again. JSONL `ImageRef`s stay. Omitted images do not count toward the 20-image, 16 MiB, 24 MiB, or 6000-token image budgets, and they do not raise the auto-compact decision.
- User-facing strings, exact: `unknown model`, `unknown model: {id}`, `ambiguous model: {id} ({provider/id, ...})`, `busy`, `does not support reasoning`, `unknown effort: {raw} ({offered})`, `current model missing`, `route not in config: {provider}/{model}`, `route save failed`, `model switch failed`, `endpoint override applies to provider default`, `missing thinking_level_map`, `thinking_level_map ignored`, `unknown thinking level: {key}`, `unknown input: {token}`, `duplicate provider id: {id}`, `duplicate model id: {provider}/{id}`, `provider id default is reserved`.
- `--api`, `--base-url`, `NANOBUILD_BASE_URL`, and `NANOBUILD_API_KEY` affect only implicit `default`. They never rewrite a named provider. `--model` and `NANOBUILD_MODEL` select across the whole catalog. Context-window flags and env vars apply only to the model selected at startup.
- Discovery credentials stay as they are today, per provider: same-origin or `models_inherit_request_config = true` inherits auth, headers, and inference query. A cross-origin catalog without that flag does not.
- A provider id of `default` is reserved. Empty `[[models]]` on the implicit provider still synthesizes one entry for the startup model id. A named provider with no valid models is skipped and does not synthesize `grok-4`.
- `/model` and `/effort` do not write `config.toml`. Persist the route, then ack the sampler, then update the footer. A failed route write changes nothing. A failed sampler ack means the endpoint did not change. A failed compensating route write sets `sampling_blocked`. `start_turn` returns before any sampling until a later align clears it.
- JSONL support is 3. A file with no route stays v1 or v2. Writers that do not add a route keep header 2: session spawn, system-prompt refresh, tool-result repair, and compaction of a route-free transcript. The first route write, and any atomic rewrite whose items already contain a route, emits `{"schema_version":3}`. The usage sidecar stays at schema 2 and does not follow the JSONL constant. A header newer than the reader's supported version is `UnsupportedSchema`, not a skipped row. A reader whose support is 2 rejects header 3. A route does not make a session non-empty.
- One cargo invocation per step, one test filter. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. Never `cargo test --workspace`. Never `cargo test --bin nanobuild`. `session_ui` tests are `cargo test -p nanobuild --offline --lib -- <filter>`, not `--test session_ui_tests`.
- If cargo reports a stale `shell` rlib, touch a shell or nanobuild file already being edited and rerun the same command. Do not commit a whitespace-only touch.
- rustc on PATH is 1.98. Do not point `RUSTC` at 1.85. Still name closure types when inference fails (E0282) and name lifetimes on returned spans (E0106). Do not use `let` chains or `is_multiple_of`.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer.
- Do not add OAuth, a bundled catalog, `--provider`, Ctrl+S to save effort, per-model `api` / `base_url`, thinking budgets, price, or prompt-cache lifetimes.

## File map

| File | Responsibility |
| --- | --- |
| `crates/protocol/src/thinking.rs` | `ThinkingLevel`, parse, clamp |
| `crates/protocol/src/conversation.rs` | `RouteItem`, `ReasoningRequest`, image-filter snapshot |
| `crates/protocol/src/conversation/chat_completions.rs` | top-level `reasoning_effort` |
| `crates/protocol/src/conversation/responses.rs` | `reasoning.effort` |
| `crates/protocol/src/conversation/messages.rs` | adaptive / disabled thinking plus `output_config.effort` |
| `crates/nanobuild/src/config.rs` | providers, implicit `default`, startup resolution, CLI endpoint scope, `0600` for a nested `api_key` |
| `crates/nanobuild/src/lib.rs` | startup `SamplerConfig` still reads the flat `AppConfig` fields after resolution |
| `crates/sampler/src/config.rs` | fingerprint helper; `SamplerConfig` gains generation and image acceptance |
| `crates/sampler/src/actor.rs` | acknowledged retarget; per-field discovery; stale discovery drop |
| `crates/sampler/src/handle.rs` | `update_endpoint` round trip |
| `crates/chat/src/persist.rs` | JSONL support 3; route-free writers stay at 2; atomic upgrade on first route |
| `crates/chat/src/usage.rs` | sidecar schema stays 2 |
| `crates/chat/src/compact.rs` | fit stays image-aware; the shell caller passes the filtered copy |
| `crates/chat/src/session_preview.rs` | route is not a user turn |
| `crates/shell/src/session/commands.rs` | `SetModel`, `SetEffort`, `ReplaceRoutes` |
| `crates/shell/src/session/actor.rs` | validate, persist, ack, compensate; rewind rejects `SetModel` |
| `crates/shell/src/session/events.rs` | `ImagesOmitted` once per user turn |
| `crates/shell/src/session/mod.rs` | `TurnCtx` holds `RouteSnapshot`s and `sampling_blocked` |
| `crates/shell/src/session/turn.rs` | filter snapshot before estimate and submit |
| `crates/shell/src/session/compact.rs` | same snapshot; keep the last route |
| `crates/shell/src/host.rs` | new session writes the first route; resume rebinds from the file |
| `crates/nanobuild/src/input.rs` | `/model` token and `/effort` |
| `crates/nanobuild/src/tui/slash.rs` | palette order and ghosts |
| `crates/nanobuild/src/tui/overlays/model.rs` | qualified labels |
| `crates/nanobuild/src/tui/overlays/effort.rs` | effort card |
| `crates/nanobuild/src/session_ui/overlay_build.rs` | status rows, command handlers |
| `crates/nanobuild/src/session_ui/runtime.rs` | live route slot read by `/new` and `/clear` |
| `crates/nanobuild/src/session_ui/session_ops.rs` | factory uses the live snapshot, not the process-start sampler |
| `crates/nanobuild/src/settings_menu.rs` | Startup model writes `provider` and `model`, or removes `provider` |
| `README.md`, `README.zh-CN.md` | config example and `/effort` |

---

### Task 1: Thinking levels and clamp

**Files:**
- Create: `crates/protocol/src/thinking.rs`
- Modify: `crates/protocol/src/lib.rs` (export the module)
- Test: `crates/protocol/src/thinking.rs` `mod tests`

**Interfaces:**
- Consumes: nothing
- Produces:
  - `ThinkingLevel` with variants `Off`, `Minimal`, `Low`, `Medium`, `High`, `Xhigh`, `Max`
  - `ThinkingLevel::ORDER: [ThinkingLevel; 7]` in the spec order
  - `fn parse(raw: &str) -> Option<ThinkingLevel>` — ASCII case-insensitive; anything else is `None`
  - `fn as_str(self) -> &'static str` — lowercase spec spellings
  - `fn clamp_thinking_level(requested: ThinkingLevel, available: &[ThinkingLevel]) -> Option<ThinkingLevel>` — `None` when `available` is empty; otherwise the requested level, else the next later level in `ORDER` that is available, else the nearest earlier one

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn clamp_walks_forward_then_backward() {
    let available = [ThinkingLevel::Low, ThinkingLevel::High];
    assert_eq!(clamp_thinking_level(ThinkingLevel::Medium, &available), Some(ThinkingLevel::High));
    assert_eq!(clamp_thinking_level(ThinkingLevel::Xhigh, &available), Some(ThinkingLevel::High));
    assert_eq!(clamp_thinking_level(ThinkingLevel::Off, &available), Some(ThinkingLevel::Low));
    assert_eq!(clamp_thinking_level(ThinkingLevel::High, &available), Some(ThinkingLevel::High));
}

#[test]
fn parse_rejects_unknown_and_accepts_any_ascii_case() {
    assert_eq!(ThinkingLevel::parse("HIGH"), Some(ThinkingLevel::High));
    assert_eq!(ThinkingLevel::parse("x-high"), None);
}
```

- [ ] **Step 2: Run the test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p protocol --offline --lib -- clamp_walks_forward_then_backward`

Expected: FAIL to compile, `clamp_thinking_level` is missing.

- [ ] **Step 3: Implement `thinking.rs` and export it**

Keep the module free of provider or UI types. `ORDER` is the only ordering source.

- [ ] **Step 4: Run both tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p protocol --offline --lib -- thinking::`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/protocol/src/thinking.rs crates/protocol/src/lib.rs
git commit -m "feat(protocol): add thinking levels and clamp"
```

---

### Task 2: Parse providers and the implicit catalog

**Files:**
- Modify: `crates/nanobuild/src/config.rs` (`FileConfig`, `AppConfig`, `ModelCatalogEntry`, `load_config_with_dir`, `load_model_catalog`)
- Modify: `crates/nanobuild/src/lib.rs` (re-export new types used by the TUI)
- Test: `crates/nanobuild/src/config.rs` `mod tests`

**Interfaces:**
- Consumes: `ThinkingLevel` from Task 1; existing `ApiBackend`, `AuthScheme`, `fallback_model_catalog`
- Produces:
  - `ModelCapabilities { id, name, context_window, max_completion_tokens, accepts_images, reasoning, startup_thinking: Option<ThinkingLevel>, thinking_map: BTreeMap<ThinkingLevel, String> }`
  - `ProviderDefinition { route_name, api, base_url, auth, api_key, headers, query_params, model_discovery, models_url, models_inherit_request_config, include_stream_options, models: Vec<ModelCapabilities> }`
  - `ProviderCatalog { providers: Vec<ProviderDefinition>, warnings: Vec<String> }`
  - `fn load_provider_catalog(file_text: Option<&str>, implicit_model_id: &str) -> Result<ProviderCatalog, ConfigError>`
  - `AppConfig` keeps today's single-endpoint fields for the process startup route. Add `catalog: ProviderCatalog`, `route_name: String`, `accepts_images: bool`, `reasoning: bool`, `thinking_level: Option<ThinkingLevel>`, `thinking_map: BTreeMap<ThinkingLevel, String>`

Parsing rules from spec §3 and §3.1:

- No `[[providers]]`: one provider, route name `default`, fed by the top-level connection keys.
- `[[providers]]` plus any top-level connection key also synthesizes `default`. `provider`, `model`, and `default_thinking_level` are not connection keys.
- A named provider whose id is `default` is skipped with `provider id default is reserved`.
- Duplicate provider ids: keep the first, warn `duplicate provider id: {id}`.
- Duplicate model ids inside one provider: later entry wins, warn `duplicate model id: {provider}/{id}`.
- `reasoning = true` with no remaining map entries: skip that model, warn `missing thinking_level_map`.
- `reasoning = false` with a map: ignore the map, warn `thinking_level_map ignored`.
- Unknown map keys and unknown `input` tokens warn and drop. Only non-empty strings enter `thinking_map`.
- A model `thinking_level` that is not a key in the remaining map warns and leaves `startup_thinking` as `None`.
- `default_thinking_level` missing or not one of the seven levels warns when the raw value is present and not a level, and the effective default is `Medium`.
- Named-provider models omit `input` → `accepts_images = false`. Implicit models omit `input` → `accepts_images = true`.
- Implicit provider with missing or empty `[[models]]`: one synthetic entry whose id and name are `implicit_model_id`, no window override, `accepts_images = true`, `reasoning = false`. This is today's `fallback_model_catalog`.
- A named provider with no valid models is absent from `providers`.
- `NANOBUILD_API_KEY` fills only `default`. A named provider never reads it.
- Missing key, bad `api`, bad `base_url`, or a missing `env_http_headers` variable skips that provider and warns. It does not fail the whole file when another provider remains. Invalid TOML still fails the whole file.
- `load_provider_catalog` may return an empty `providers` list. That is a successful parse. Task 3 turns an empty catalog, or a startup token that names a skipped provider, into `ConfigError`. Do not do that exit in this task.
- `write_config_atomic`'s `has_key` is true when any `api_key` field is present, including under `[[providers]]`. Do not require a top-level `api_key`. A later settings rewrite of an unrelated key must leave the file mode `0600`.

- [ ] **Step 1: Write the failing tests**

Name every new test `provider_catalog_…`. Cover at least:

- `provider_catalog_without_models_array_synthesizes_startup_model`: no `[[providers]]` and no `[[models]]` yields one `default` model equal to `implicit_model_id`, `accepts_images == true`, `reasoning == false`
- `provider` + `model` + `[[providers]]` and no connection keys does not synthesize `default`
- top-level `base_url` beside `[[providers]]` does synthesize `default`
- named provider id `default` is skipped
- `reasoning = true` without a map skips the model and warns `missing thinking_level_map`
- named model without `input` has `accepts_images == false`
- `NANOBUILD_API_KEY` is not copied onto a named provider
- `provider_catalog_nested_api_key_keeps_mode_0600`: a file whose only secret is `[[providers]].api_key` is still mode `0600` after `write_top_level_string` of an unrelated key

- [ ] **Step 2: Run one new test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib -- provider_catalog_without_models_array_synthesizes_startup_model`

Expected: FAIL, function or assertion missing.

- [ ] **Step 3: Implement parsing**

`load_config_with_dir` calls `load_provider_catalog` after the file parses. Do not yet change startup selection beyond filling `AppConfig` from the implicit provider when that is the only provider. Task 3 owns token resolution. Until Task 3, a file that only has named providers may still load the historical single endpoint; do not pretend that path is finished.

- [ ] **Step 4: Re-run the new tests in this task with one filter prefix**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib -- provider_catalog_`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/config.rs crates/nanobuild/src/lib.rs
git commit -m "feat(config): parse provider catalogs"
```

---

### Task 3: Resolve startup route and CLI endpoint scope

**Files:**
- Modify: `crates/nanobuild/src/config.rs` (`load_config_with_dir`)
- Test: `crates/nanobuild/src/config.rs` `mod tests` and `crates/nanobuild/tests/cli_config.rs` only if an existing integration test must keep compiling

**Interfaces:**
- Consumes: `ProviderCatalog`, `ModelCapabilities`, `ThinkingLevel::parse`, `clamp_thinking_level`
- Produces:
  - `enum ModelTokenError { Unknown { token: String }, Ambiguous { token: String, choices: Vec<String> } }`
  - `struct ResolvedModel { route_name: String, model: ModelCapabilities }`
  - `fn resolve_model_token(catalog: &ProviderCatalog, token: &str) -> Result<ResolvedModel, ModelTokenError>`
  - `AppConfig.route_name`, windows, `accepts_images`, `reasoning`, `thinking_level`, `thinking_map` describe the startup route after resolution

Token rules from spec §4:

1. If the token contains `/` and the text before the first `/` equals a catalog route name, the remainder is that provider's model id. Missing model is `Unknown` for the whole token. Do not fall through.
2. Otherwise search the whole token as a model id. One match selects it. Zero is `Unknown`. Two or more is `Ambiguous`, choices in catalog order as `route/id`.
3. `Qwen/Qwen3-32B` with no provider `Qwen` is rule 2.
4. File keys `provider` and `model` together do not split `model` on `/`. `model` is an id inside that provider.
5. `--model` and `NANOBUILD_MODEL` use the token rules and override the file keys. An unknown or ambiguous token fails startup. Do not substitute another model.
6. Unspecified startup: valid implicit `default` wins over named providers. Otherwise the first valid named provider's first model.
7. Non-empty implicit `[[models]]` that does not contain the startup id still starts as that id. Do not insert it into the catalog.
8. Startup thinking is the model `startup_thinking`, else `default_thinking_level`, else `Medium`, then clamp. `reasoning == false` stores no thinking level.
9. Window precedence for the startup model is CLI, env, model field, implicit top-level field, discovery later, then `256000` / `8192`. Record whether the model field or the top-level field set the override so discovery will not replace it.
10. Before returning, copy the resolved provider onto the existing flat `AppConfig` fields: `api`, `base_url`, `api_key`, `auth`, headers, query, discovery fields, `model`, both windows, and both override flags. `crates/nanobuild/src/lib.rs` keeps building `SamplerConfig` and `derive_provider_scope(..., None, ...)` from those fields. Do not add a second sampler builder.
11. No usable model left, or `--model` / `NANOBUILD_MODEL` / `provider` names a provider this parse skipped: return `ConfigError` and do not fall through to the built-in xAI endpoint. A non-empty implicit `[[models]]` that simply omits the startup id is rule 7, not this failure.

CLI endpoint scope from spec §4.1:

- With no `[[providers]]`, `--api`, `--base-url`, `NANOBUILD_BASE_URL`, and `NANOBUILD_API_KEY` behave exactly as today.
- With `[[providers]]`, those overrides touch only `default`. They do not edit named providers and they do not write the file.
- Passing `--api`, `--base-url`, or `NANOBUILD_BASE_URL` when the file would not have synthesized `default` synthesizes one for this process.
- When that override is active and the startup route is not `default`, `AppConfig` exposes `endpoint_override_notice: Option<&'static str>` equal to `endpoint override applies to provider default`. The session UI toasts it once at startup. Task 10 wires the toast; this task only sets the flag.

- [ ] **Step 1: Write the failing tests**

Name every new test in this task `resolve_model_token_…`, including the startup failures, so the filter below runs them. Assert `resolve_model_token` on a catalog with `default` / `Qwen/Qwen3-32B` and no provider `Qwen`. Assert the same token against a catalog that also has provider `Qwen` with model `Qwen3-32B` selects `Qwen` / `Qwen3-32B` and does not fall back. Assert `--base-url` beside a named provider leaves that provider's `base_url` unchanged and sets the notice when startup is the named provider. Assert the flat `AppConfig` fields match the selected named provider, not the built-in endpoint. Assert a non-empty implicit `[[models]]` that omits the startup id still loads and does not insert that id. Assert every provider skipped, and a startup token that names a skipped provider, both return `ConfigError`.

- [ ] **Step 2: Run**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib -- resolve_model_token_`

Expected: FAIL.

- [ ] **Step 3: Implement resolution inside `load_config_with_dir`**

Startup failure for a named missing provider, a skipped provider the user named, an empty catalog, or an ambiguous `--model` returns `ConfigError`. Add variants only if the existing `BadApi` / `MissingApiKey` style cannot carry the spec sentence. The displayed sentence must be the spec string. Copy the resolved provider onto the flat fields before return.

- [ ] **Step 4: Run**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib -- resolve_model_token_`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib -- endpoint_override_does_not_rewrite_named_provider`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/config.rs crates/nanobuild/src/lib.rs
git commit -m "feat(config): resolve provider startup routes"
```

---

### Task 4: Encode reasoning on the three APIs

**Files:**
- Modify: `crates/protocol/src/conversation.rs` (`ConversationRequest`)
- Modify: `crates/protocol/src/conversation/chat_completions.rs`
- Modify: `crates/protocol/src/conversation/responses.rs`
- Modify: `crates/protocol/src/conversation/messages.rs`
- Test: `crates/protocol/tests/chat_completions.rs`, `crates/protocol/tests/responses.rs`, `crates/protocol/tests/messages.rs`

**Interfaces:**
- Consumes: nothing from the catalog. The caller passes an already resolved wire value.
- Produces:
  - `enum ReasoningRequest { Omit, Effort(String), MessagesAdaptive { effort: String }, MessagesDisabled }`
  - `ConversationRequest.reasoning: ReasoningRequest`, `#[serde(default, skip_serializing)]`, default `Omit`
  - `fn with_reasoning(self, reasoning: ReasoningRequest) -> Self`

Encoder behavior from spec §6:

- `Effort` on chat completions sets top-level `reasoning_effort` to that string. `Omit`, `MessagesAdaptive`, and `MessagesDisabled` omit the field on this API.
- `Effort` on responses sets `reasoning.effort`. The other variants omit `reasoning`.
- `MessagesAdaptive` sets `thinking` to `{"type":"adaptive","display":"summarized"}` and `output_config.effort` to the string.
- `MessagesDisabled` sets `thinking` to `{"type":"disabled"}` and omits `output_config`.
- `Omit` and `Effort` on messages omit both `thinking` and `output_config`. The session layer must not send `Effort` to Messages; Task 8 chooses `MessagesAdaptive` or `MessagesDisabled`.

- [ ] **Step 1: Write three failing assertions**

One test per API file. Chat: `Effort("low")` yields `"reasoning_effort": "low"`, and `Omit` has no key. Responses: `Effort("xhigh")` yields `reasoning.effort == "xhigh"`. Messages: adaptive carries both objects; disabled has thinking type `disabled` and no `output_config`; `Omit` has neither.

- [ ] **Step 2: Run**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p protocol --offline --test chat_completions -- reasoning_effort`

Expected: FAIL.

- [ ] **Step 3: Add the field and the three encoder branches**

Do not invent `budget_tokens` or `block_binding`.

- [ ] **Step 4: Run the three test targets one at a time**

Run each of:

- `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p protocol --offline --test chat_completions -- reasoning_effort`
- `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p protocol --offline --test responses -- reasoning_effort`
- `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p protocol --offline --test messages -- reasoning_effort`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/protocol/src/conversation.rs crates/protocol/src/conversation/chat_completions.rs crates/protocol/src/conversation/responses.rs crates/protocol/src/conversation/messages.rs crates/protocol/tests/chat_completions.rs crates/protocol/tests/responses.rs crates/protocol/tests/messages.rs
git commit -m "feat(protocol): encode per-api reasoning effort"
```

---

### Task 5: Filter images before budget and encoding

**Files:**
- Modify: `crates/protocol/src/conversation.rs`
- Modify: `crates/shell/src/session/turn.rs` (both `estimate_request_token_budget` call sites, around lines 580 and 717)
- Modify: `crates/shell/src/session/compact.rs` (every `estimate_request_token_budget` on a model-bound request, and the history passed to `fit_conversation_to_budget`)
- Modify: `crates/shell/src/session/events.rs` (`SessionEvent::ImagesOmitted`)
- Test: `crates/protocol/tests/image_filter.rs`; `crates/shell/src/session/compact.rs` next to `compact_occupancy_takes_max_of_ledger_and_conservative`

**Interfaces:**
- Consumes: `ConversationItem` image fields already on `UserItem` and `ToolResultItem`
- Produces:
  - `struct ImageFilter { items: Vec<ConversationItem>, omitted: bool }`
  - `fn filter_images_for_model(items: &[ConversationItem], accepts_images: bool) -> ImageFilter`
  - When `accepts_images` is true, `items` is a clone and `omitted` is false
  - When false, user image blocks become one placeholder sentence for a contiguous run; tool-result images are dropped from `images` and one placeholder line is appended to that tool's request text; `omitted` is true if any image was removed
  - The function does not write JSONL

Wire it once per sampling attempt, and toast once per user turn:

- `TurnCtx` gains `accepts_images: bool`, set from the active route and updated by Task 8.
- In `turn.rs`, filter `req.items` immediately after `apply_current_user_attachments` and before `estimate_request_token_budget`. Submit that same `req` with `submit_with_token_estimate` and the filtered estimate. `image_prepare` runs inside the sampler on the submitted request, so the 20-image, 16 MiB, and 24 MiB caps never see the omitted images.
- Auto-compact occupancy for this attempt uses that filtered estimate. When `accepts_images` is false, do not let `TokenLedger::authoritative_total` raise the decision: that total can still include image tokens from earlier models. `compact_occupancy` may keep its max for a text-and-image route.
- After `compact_chat` returns `Compacted`, the loop already rebuilds the request. The next iteration filters again. Do not reuse the pre-compact snapshot.
- `compact.rs` filters history before `fit_conversation_to_budget` and before the summary request. `fit_conversation_to_budget` and `estimate_items_tokens` stay image-aware and do not learn about models. Stored tail items and JSONL keep their `ImageRef`s. The summary request is the filtered copy.
- When `omitted` is true and the attempt is submitted, emit `SessionEvent::ImagesOmitted` once for that user turn. A compaction retry in the same turn does not emit again. Do not emit when the attempt is cancelled before submit. Do not toast from the encoder or from the turn. Task 10 toasts `images omitted for this model`, kind Info, from that event.

- [ ] **Step 1: Write the failing protocol test**

A user item with text plus two images and `accepts_images = false` becomes text plus one `(image omitted: model does not support images)` and `omitted == true`. The input slice is unchanged. `accepts_images = true` keeps both images and `omitted == false`.

- [ ] **Step 2: Run**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p protocol --offline --test image_filter -- filter_images_for_model`

Expected: FAIL, test binary or function missing.

- [ ] **Step 3: Implement the filter and call it from turn and compact**

Emit `SessionEvent::ImagesOmitted` from the turn once per user turn, not per image and not per compaction retry. Task 10 owns the toast.

- [ ] **Step 4: Run the protocol test, then the shell occupancy test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p protocol --offline --test image_filter -- filter_images_for_model`

Expected: PASS.

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --lib -- text_only_route_ignores_image_tokens_for_compact`

Expected: PASS. The test sets an authoritative total that includes image tokens and asserts the text-only route stays under the compact threshold that the unfiltered total would cross.

- [ ] **Step 5: Commit**

```bash
git add crates/protocol/src/conversation.rs crates/protocol/tests/image_filter.rs crates/shell/src/session/turn.rs crates/shell/src/session/compact.rs crates/shell/src/session/events.rs
git commit -m "feat(shell): budget and encode the image-filtered snapshot"
```

---

### Task 6: Route items and schema v3

**Files:**
- Modify: `crates/protocol/src/conversation.rs` (`ConversationItem`)
- Modify: `crates/chat/src/persist.rs`
- Modify: `crates/chat/src/handle.rs` and `crates/chat/src/usage.rs` (sidecar stays at 2; route-free rewrites stay at header 2)
- Modify: `crates/chat/src/actor.rs` (`SchemaV3` append and rewrite)
- Modify: `crates/chat/src/session_preview.rs`
- Modify: every `match` on `ConversationItem` that the compiler reports
- Test: `crates/chat/src/persist.rs` tests, `crates/chat/src/session_preview.rs` tests

**Interfaces:**
- Consumes: `ThinkingLevel` (serde snake_case via `as_str` / `parse`, or `#[serde(rename_all = "snake_case")]`)
- Produces:
  - `ConversationItem::Route(RouteItem)`
  - `RouteItem { provider: String, model: String, thinking: Option<ThinkingLevel> }` with `thinking` skipped when `None`
  - `JSONL_SCHEMA_VERSION == 3` is the highest header this binary accepts. `ROUTE_FREE_SCHEMA_VERSION == 2` is what route-free writers emit. `META_SCHEMA_VERSION == 2` is the usage sidecar. `SessionMeta::new` uses the sidecar constant. Do not point it at the JSONL constant. Update `session_meta_new_writes_schema_version_constant` so it still expects sidecar `2`.
  - `async fn append_route_item(path, item) -> ChatResult<()>` which upgrades v1/v2 by atomic rewrite and appends on an existing v3 file
  - `write_header` takes the version to write. `write_jsonl_file_atomic` writes `3` only when `items` contain a `Route`. Otherwise it writes `2`, including a rewrite of an older route-free file. That matches today's route-free header and does not invent a v3 file.
  - Readers: header `> JSONL_SCHEMA_VERSION` returns `ChatError::UnsupportedSchema`. The comparison stays `found > supported`. A v3 route deserializes. A corrupt route line still warns and skips under the existing malformed-line rule.
  - `conversation_has_user_turn` ignores `Route`

Match arms that see a route: encoders, compact fit, rewind cut, and usage estimates skip it. A route is not a model message. Do not render it in the transcript. `ChatPersistence::append` must accept `SchemaV3`. `rewrite` and `load_with_environment` set the format from the version they actually wrote, not from a hardcoded `SchemaV2`.

Upgrade rule from spec §11.1:

- Files with no route stay v1 or v2.
- Opening a file, refreshing the system prompt, or repairing missing tool results does not raise the header. Those rewrites call the atomic writer with version 2 unless a route is already in the items.
- The first route write, when the header is not 3, rewrites the existing items plus the new route under `{"schema_version":3}` through `write_jsonl_file_atomic`. Failure leaves the old file in place and returns the error. The caller must not change sampler state.
- Later route writes append one JSON line.
- Compaction of a transcript that already contains a route writes header 3, because the items contain a route. Compaction of a route-free transcript stays at 2. Task 9 is what copies the route into the compacted items.

- [ ] **Step 1: Write the failing tests**

Name them `route_schema_…`.

- v1 bytes without a route still load, and `conversation_has_user_turn` is false for system + route only
- v2 file is unchanged until `append_route_item`; after success the first line is `{"schema_version":3}` and the old user row is still present
- a system-prompt refresh, a tool-result repair, and `spawn_with_environment` on a route-free file still start with header 2
- `fault::fail_atomic_replace_for` during that upgrade leaves the original v2 bytes
- the header check is `found > supported`. `found == 3` with `supported == 2` is `UnsupportedSchema`. `found == 4` with `supported == 3` is `UnsupportedSchema`. Do not special-case v3 as a skipped row.

- [ ] **Step 2: Run**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p chat --offline --lib -- route_schema_`

Expected: FAIL.

- [ ] **Step 3: Implement the item, the upgrade, and the match arms**

`PersistenceFormat` needs a `SchemaV3` arm. `from_schema_version` maps `<= 1` to `LegacyV1`, `2` to `SchemaV2`, and `3` to `SchemaV3`. `found > JSONL_SCHEMA_VERSION` is still rejected before that mapping. Split the sidecar constant out of the JSONL constant in `usage.rs` and `handle.rs` so an existing v2 sidecar still restores the ledger.

- [ ] **Step 4: Run**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p chat --offline --lib -- route_schema_`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/protocol/src/conversation.rs crates/chat/src/persist.rs crates/chat/src/session_preview.rs crates/chat/src/actor.rs crates/chat/src/handle.rs crates/chat/src/usage.rs crates/protocol/src/conversation/messages.rs crates/protocol/src/conversation/responses.rs crates/protocol/src/conversation/chat_completions.rs
git commit -m "feat(chat): persist session routes at schema v3"
```

Add any other files the compiler forced you to touch. Do not add unrelated dirty files.

---

### Task 7: Acknowledged endpoint switch and discovery generation

**Files:**
- Modify: `crates/sampler/src/config.rs`
- Modify: `crates/sampler/src/handle.rs`
- Modify: `crates/sampler/src/actor.rs`
- Modify: `crates/sampler/src/models.rs` only to thread the existing inherit flag; do not relax `cross_origin_models_url_does_not_receive_inference_secrets_by_default`
- Test: `crates/sampler/src/config.rs` tests, `crates/sampler/src/actor.rs` or `crates/sampler/src/models.rs` tests

**Interfaces:**
- Consumes: `derive_provider_scope(..., None, model, base_url)` for every live scope
- Produces:
  - `struct EndpointUpdate { base_url, api_key, api_backend, auth_scheme, headers, query_params, model, context_window, max_completion_tokens, context_window_overridden, max_completion_tokens_overridden, model_discovery, models_url, models_inherit_request_config, include_stream_options, accepts_images }`
  - `SamplerHandle::update_endpoint(&self, update: EndpointUpdate) -> Result<(), String>` waits for `oneshot`. `Err` means the actor rejected the command or the channel closed, and the previous endpoint is still current.
  - `SamplerConfig.generation: u64` starts at 0 and increments only after a successful apply
  - `DiscoveryFinished` carries `generation`, `backend`, `provider_id` (the fingerprint), and `model`. `merge_discovered_windows` returns false unless all four match the current config. A match may update windows only. It must not write `accepts_images`.

`update_endpoint` assigns `context_window`, `max_completion_tokens`, and both override flags outright. Do not reuse `apply_model_update`'s `if let Some` merge. A target model that omits a window field stores the built-in `256000` or `8192` and sets that field's `overridden` flag to false. CLI and env windows are not part of this update; Task 3 already applied them to the startup model only.

Discovery then fills only fields whose `overridden` flag is false. Spawn it unless both flags are true. Delete `maybe_spawn_rediscovery`'s early return that skips discovery when either window `Option` is `Some`. One written field must not block discovery of the other.

Keep `update_model` as a wrapper that calls `update_endpoint` with the current endpoint fields if tests still use it. New session code in Task 8 calls `update_endpoint` only. The wrapper must pass absolute windows and flags, not `Option`s that mean "leave the previous model".

Discovery credential rule is unchanged: `fetch_model_capabilities` already gates on `same_origin || models_inherit_request_config`. The retarget must copy those fields from the selected provider. Add a regression that two providers can discover independently and a late finish from provider A does not change provider B's window when both models share an id.

- [ ] **Step 1: Write the failing tests**

- two `derive_provider_scope(..., None, "m", url)` calls with different URLs produce different `provider_id`s, both starting with `endpoint-`
- a `DiscoveryFinished` whose model id matches but whose generation or fingerprint does not leaves `context_window` unchanged
- `endpoint_update_one_override_still_fills_the_other_window`: a model with only `context_window` overridden still accepts a discovered `max_completion_tokens`
- `endpoint_update_clears_previous_model_window`: switching to a model that omits `context_window` stores `256000` and `context_window_overridden == false`, not the previous model's window

- [ ] **Step 2: Run**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p sampler --offline --lib -- discovery_generation_mismatch_drops_windows`

Expected: FAIL.

- [ ] **Step 3: Implement the ack and the generation check**

`maybe_spawn_rediscovery` captures the four identity fields when the task is spawned. The actor applies the merge only when they still match. Assign windows and override flags from `EndpointUpdate` directly. Spawn discovery when either override flag is still false.

- [ ] **Step 4: Run the new test, then the existing cross-origin test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p sampler --offline --lib -- discovery_generation_mismatch_drops_windows`

Expected: PASS.

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p sampler --offline --lib -- endpoint_update_`

Expected: PASS.

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p sampler --offline --lib -- cross_origin_models_url_does_not_receive_inference_secrets_by_default`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/sampler/src/config.rs crates/sampler/src/handle.rs crates/sampler/src/actor.rs crates/sampler/src/models.rs
git commit -m "feat(sampler): acknowledge endpoint switches and drop stale discovery"
```

---

### Task 8: Atomic `/model` and `/effort` on the session

**Files:**
- Modify: `crates/shell/src/session/commands.rs` (`SetModel`, `SetEffort`, `ReplaceRoutes`)
- Modify: `crates/shell/src/session/handle.rs`
- Modify: `crates/shell/src/session/actor.rs` (`apply_set_model`, the effort arm, and the rewind mailbox select)
- Modify: `crates/shell/src/session/mod.rs` (`TurnCtx`)
- Modify: `crates/shell/src/session/turn.rs` (`TurnCtx` thinking and `accepts_images`; `start_turn` honors `sampling_blocked`)
- Test: `crates/shell` session tests. Prefer `--lib` if the test module lives there; otherwise one existing test target that already drives the actor.

**Interfaces:**
- Consumes: `append_route_item`, `SamplerHandle::update_endpoint`, `ReasoningRequest`, `clamp_thinking_level`, `filter_images_for_model`, `derive_provider_scope`
- Produces:
  - `struct RouteSnapshot { route_name, model_id, endpoint: EndpointUpdate, reasoning: bool, startup_thinking: Option<ThinkingLevel>, thinking_map: BTreeMap<ThinkingLevel, String> }` in `shell`. `EndpointUpdate` already carries windows, `accepts_images`, and discovery fields. Nanobuild converts `ProviderCatalog` into this list. Shell does not import `nanobuild`.
  - `SessionHandle::replace_routes(routes: Vec<RouteSnapshot>, default_thinking_level: ThinkingLevel)` replaces `TurnCtx.routes` and the default level. It does not change the live endpoint.
  - `SessionHandle::set_route(route_name: String, model_id: String) -> Result<(), String>` looks up `TurnCtx.routes`. The actor recomputes thinking. The UI does not pass a pre-clamped level or a hand-built `EndpointUpdate`.
  - `SessionHandle::set_effort(level: ThinkingLevel) -> Result<(), String>`
  - `TurnCtx` fields: `routes`, `default_thinking_level`, `route_name`, `accepts_images`, `reasoning`, `thinking_level: Option<ThinkingLevel>`, `thinking_map`, `sampling_blocked`

`/model` order from spec §11.2, implemented inside the actor so the UI cannot update early:

1. Reject with `busy` when `running`, `queued`, compact, rewind, or skills reload is active. Manual compact already returns `busy` from its mailbox select. `run_rewind` today awaits without reading the mailbox, so a `SetModel` queued during rewind would run afterwards and overwrite the restored route. Poll the mailbox while rewind runs, the same way `run_manual_compact` does, and answer `SetModel` with `busy`. `/effort` still does not look at busy.
2. Resolve `route_name` / `model_id` in `TurnCtx.routes`. Missing is `unknown model` and writes nothing.
3. Same provider and model as the live route: return `Ok` without appending and without recomputing thinking. The UI closes the card. An `/effort` chosen on this model stays.
4. Otherwise recompute thinking from that snapshot's `startup_thinking`, else `default_thinking_level`, else `Medium`, then clamp against that snapshot's map. `reasoning == false` stores no thinking level. Do not reuse the previous model's level. Append the new route, including the recomputed thinking. On error, return `route save failed` and do not call the sampler.
5. `update_endpoint(snapshot.endpoint).await`. The sampler returns `Err` without applying. On `Err`, append a route with the previous provider, model, and thinking. If that append works, return `model switch failed`. If it fails, return `route save failed` and set `sampling_blocked = true`.
6. On `Ok`, store the snapshot's map, `reasoning`, `accepts_images`, and the recomputed thinking on `TurnCtx`. Rebuild `TurnCtx.provider_scope` with `derive_provider_scope(backend, None, model, base_url)`. Clear `sampling_blocked`. The footer update is the caller's job after `Ok`.

`start_turn` returns before `submit` while `sampling_blocked` is set. Complete that prompt with `model switch failed`. Do not sample.

`/effort` does not check busy and does not call `update_endpoint`. `reasoning == false` returns `does not support reasoning` and writes nothing. A level that is already current returns `Ok` and does not append. Otherwise validate the level is in `thinking_map`, append the route, then store the canonical level. The in-flight request keeps the old `ReasoningRequest` because it was already built.

Building a request:

- Chat completions and responses: `ReasoningRequest::Effort(map[level])` when a level is selected, else `Omit`.
- Messages: non-`off` → `MessagesAdaptive { effort: map[level] }`; `Off` → `MessagesDisabled`; no reasoning → `Omit`.
- `level` is looked up in the current map at request build, not stored as the wire string.

Switching models uses the target snapshot only. It does not read an earlier `/effort` for that model.

- [ ] **Step 1: Write the failing tests**

Name them `session_route_…`.

- `session_route_write_failure_keeps_endpoint`: a route append error (read-only session path or the atomic-replace fault) leaves the sampler model unchanged
- sampler channel closed after a successful route append writes a compensating route whose provider and model are the old ones, and `set_route` returns `model switch failed`
- compensating append failure sets `sampling_blocked`, and the next `start_turn` does not call `submit`
- `set_effort` during `running` still changes the level used by the next request and does not change the current provider
- `set_effort` of the current level does not append a route
- after `set_route` to a different `base_url`, `TurnCtx.provider_scope.provider_id` changes and does not equal the route name
- `SetModel` received while `run_rewind` is in progress returns `busy` and leaves the restored model in place

- [ ] **Step 2: Run one of them**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --lib -- session_route_write_failure_keeps_endpoint`

Expected: FAIL.

- [ ] **Step 3: Implement the actor order**

Delete the fire-and-forget `update_model` call from `apply_set_model`. Busy is checked before any write. `set_route` reads `RouteSnapshot` instead of trusting a caller-built endpoint. `start_turn` checks `sampling_blocked` first.

- [ ] **Step 4: Run the `session_route_` tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --lib -- session_route_`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/session/commands.rs crates/shell/src/session/handle.rs crates/shell/src/session/actor.rs crates/shell/src/session/mod.rs crates/shell/src/session/turn.rs
git commit -m "feat(shell): persist routes before switching endpoints"
```

---

### Task 9: Resume, rewind, and compaction keep the route

**Files:**
- Modify: `crates/shell/src/host.rs` (write the first route; resume rebind)
- Modify: `crates/shell/src/session/actor.rs` (rewind truncate and bind)
- Modify: `crates/shell/src/session/compact.rs` (full-replace assembly)
- Modify: `crates/nanobuild/src/session_ui/session_ops.rs` (`host_session_factory`)
- Modify: `crates/nanobuild/src/session_ui/runtime.rs` (live `RouteSnapshot` slot)
- Modify: `crates/chat/src/session_preview.rs` only if resume listing needs no change; route must stay invisible there
- Test: shell or chat tests next to the existing rewind and compact tests; `crates/nanobuild/src/session_ui_tests.rs` for empty-session exit

**Interfaces:**
- Consumes: `RouteItem`, `RouteSnapshot`, `update_endpoint`, `append_route_item`, `sampling_blocked`
- Produces: no new public type. Resume, rewind, and compact call the Task 8 align path. `/new` does not.

Behavior from spec §11:

- `host_session_factory` must not close over the process-start `SamplerConfig`. Keep two slots the closure reads at call time: the process startup snapshot, and the live snapshot. `/model` success updates the live slot. A new session (`resume_path` is `None`, including `/new` and `/clear`) builds the sampler from the live snapshot, then `host.rs` calls `append_route_item` after `spawn_with_environment`. That is the write that upgrades the new file from header 2 to 3. Do not read `config.toml` again.
- Opening an old file does not insert a route.
- Resume builds from the process startup snapshot, then reads the last `Route` item. If that provider and model are in `TurnCtx.routes`, ack `update_endpoint` for that snapshot and recompute the fingerprint with `derive_provider_scope(backend, None, model, base_url)`. Clamp thinking against the current map. Do not rewrite the file when clamping changes the level. If the pair is gone, toast `route not in config: {provider}/{model}` and keep the process startup route. No route item means the startup route and no toast.
- Resume and rewind do not append a route first. They ack `update_endpoint`. Ack failure toasts `model switch failed`, sets `sampling_blocked`, and does not mark the session as switched. It does not append a compensating route. The sampler stays on the endpoint from before the failed ack.
- Rewind drops route items after the cut, then binds to the last remaining route, or the process startup route when none remain or the remaining pair is not in the catalog. The `SetModel` reject from Task 8 stays in force during this bind.
- Full-replace compaction copies the pre-compact last route into the new transcript after the summary. The atomic rewrite writes header 3 because a route is present. Resume still finds it as the last route item.
- An empty session that only has system + route is still deleted on exit. `conversation_is_unused` stays true. Add a session UI test that `handle_exit` deletes that file.

- [ ] **Step 1: Write the failing tests**

- compact output contains the pre-compact route after the summary, and the header is 3
- rewind to before a second route leaves only the first, and the sampler model is the first route's model
- a session with only a route has `conversation_has_user_turn == false`
- `session_exit_deletes_system_and_route_only`: `handle_exit` deletes a file that contains only the system item and one route

- [ ] **Step 2: Run**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --lib -- compact_keeps_last_route`

Expected: FAIL.

- [ ] **Step 3: Implement the call sites**

Write the new-session route in `host.rs`. Point the factory at the live snapshot. Rebind resume and rewind through `update_endpoint` without appending. Do not treat `Route` as a prompt boundary or a user turn.

- [ ] **Step 4: Run**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --lib -- compact_keeps_last_route`

Expected: PASS.

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p chat --offline --lib -- conversation_has_user_turn`

Expected: PASS. Existing user-turn tests must still pass under that filter.

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib -- session_exit_deletes_system_and_route_only`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/host.rs crates/shell/src/session/actor.rs crates/shell/src/session/compact.rs crates/chat/src/session_preview.rs crates/nanobuild/src/session_ui/session_ops.rs crates/nanobuild/src/session_ui/runtime.rs crates/nanobuild/src/session_ui_tests.rs
git commit -m "feat(shell): restore and rewind session routes"
```

---

### Task 10: Slash commands, status, settings, and footer

**Files:**
- Modify: `crates/nanobuild/src/input.rs`
- Modify: `crates/nanobuild/src/tui/slash.rs`
- Modify: `crates/nanobuild/src/ui/overlay.rs` (`OverlayKind::Effort`, `OverlayOpen::Effort`)
- Create: `crates/nanobuild/src/tui/overlays/effort.rs`
- Modify: `crates/nanobuild/src/tui/overlays/model.rs` and `crates/nanobuild/src/tui/overlays/mod.rs`
- Modify: `crates/nanobuild/src/session_ui/overlay_build.rs`
- Modify: `crates/nanobuild/src/session_ui/runtime.rs` (catalog warnings, live snapshot)
- Modify: `crates/nanobuild/src/settings_menu.rs` and the settings writer in `config.rs`
- Modify: footer label helper used by `render_footer` (search `set_model` in `crates/nanobuild/src/tui`)
- Test: `crates/nanobuild/src/input.rs` tests, `crates/nanobuild/src/session_ui_tests.rs`, `crates/nanobuild/src/tui/slash.rs` tests

**Interfaces:**
- Consumes: `resolve_model_token`, `SessionHandle::set_route`, `SessionHandle::set_effort`, `SessionHandle::replace_routes`, `ProviderCatalog`
- Produces: the slash and overlay behavior in spec §8–§10

Commands:

- `/model` with no args reloads the catalog, sends `replace_routes` with the new `RouteSnapshot` list, and opens the model card. `replace_routes` does not retarget the sampler. One token uses `resolve_model_token` on the last successful catalog. More tokens are `InvalidUsage` with usage `/model [provider/id]`.
- Toast every catalog warning at process startup and again after each successful `/model` reload. Reload failure toasts `config.toml: {error}` and keeps the previous catalog and the previous snapshot list.
- Card rows and the footer model segment are the bare id when the catalog is only implicit `default`. Otherwise they are `route/id`. Current row prefix is `› `.
- Same route and model closes the card and does not append a route. `set_route` also no-ops in that case.
- Unknown token toasts `unknown model`. Ambiguous toasts `ambiguous model: {id} ({choices})`. Busy toasts `busy`.
- Footer and the headless `model {label}` line update only after `set_route` returns `Ok`.
- If the live model disappeared after a successful reload, toast `current model missing` and do not retarget.
- `/effort` sits between `/model` and `/rename`. Help text: `Set reasoning effort for this session`. Ghost: ` [level]`. `/model` ghost becomes ` [provider/id]`.
- `/effort` with no args and `reasoning == false` toasts `does not support reasoning` and does not open a card. Otherwise the card lists only `thinking_map` keys in `ThinkingLevel::ORDER`.
- Selecting the current effort only closes the card. No toast and no route append. `/effort` with one argument equal to the current level does the same, because Task 8's `set_effort` returns `Ok` without writing.
- One argument parses case-insensitively. Unknown toasts `unknown effort: {raw} ({offered})` with the offered levels joined by `, `.
- `/status` order: `model`, `thinking` (`unsupported` when reasoning is false), `input` (`text, image` or `text`), `max output`, `permission`, `follow-up`, `tokens`, `session`, `cwd`, `endpoint`. Endpoint stays the host only.
- Startup model in `/settings`: implicit-only writes top-level `model` and removes a `provider` key when one is present. Leaving that key would make the next startup treat `model` as an id inside the named provider. Multiple providers write `provider` and the bare `model`. It does not call `set_route`. A file value missing from the catalog stays at the front of the cycle list.
- Startup toast `endpoint override applies to provider default` fires once when `AppConfig.endpoint_override_notice` is set.
- Toast `images omitted for this model` once per user turn, kind Info, when `SessionEvent::ImagesOmitted` arrives. Ignore a second event from a compaction retry of that turn.
- Headless `NullView` prints the same status lines and `thinking {level}` / `does not support reasoning`. It does not open a card.

- [ ] **Step 1: Write the failing parse and status tests**

`parse_input("/effort high")` is the new slash variant. `parse_input("/effort high extra")` is `InvalidUsage`. `status_overlay_from` gains the three new rows in the spec order. A two-provider footer label is `xai/grok-4.7`. A single implicit label stays `grok-4`. Implicit-only startup-model write removes an existing `provider` key. A catalog warning is toasted when `/model` reloads.

- [ ] **Step 2: Run**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib -- parse_effort`

Expected: FAIL.

- [ ] **Step 3: Implement the command path and the effort card**

Reuse the model card's up/down/page/enter/esc behavior. Do not add search. Wire `OverlayKind::Effort` beside `Model` in the existing input priority: queue / model / effort / status / copy / rename.

- [ ] **Step 4: Run parse, status, and one session UI test**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib -- parse_effort`

Expected: PASS.

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --offline --lib -- status_overlay_includes_thinking_input_and_max_output`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/input.rs crates/nanobuild/src/tui/slash.rs crates/nanobuild/src/ui/overlay.rs crates/nanobuild/src/tui/overlays/effort.rs crates/nanobuild/src/tui/overlays/model.rs crates/nanobuild/src/tui/overlays/mod.rs crates/nanobuild/src/session_ui/overlay_build.rs crates/nanobuild/src/session_ui/runtime.rs crates/nanobuild/src/settings_menu.rs crates/nanobuild/src/config.rs
git commit -m "feat(tui): add /effort and qualified /model"
```

Include the footer and app files you actually edit.

---

### Task 11: README

**Files:**
- Modify: `README.md`
- Modify: `README.zh-CN.md`

**Interfaces:**
- Consumes: the shipped config keys and command names
- Produces: documentation only

- [ ] **Step 1: Update both READMEs**

Show a `[[providers]]` example with `thinking_level_map` and `input`. State that a file without `[[providers]]` is still the implicit provider. State that `/model` and `/effort` do not write the file, and that the picker is not filled from `{base_url}/models`. Mention `/effort` next to `/model` in the slash list. Do not document OAuth or a bundled catalog.

- [ ] **Step 2: Commit**

```bash
git add README.md README.zh-CN.md
git commit -m "docs: describe providers and /effort"
```

There is no cargo test for this task.

## Spec coverage

| Spec | Task |
| --- | --- |
| §3 catalog, §3.1 implicit and empty `[[models]]`, §3.2 parse warnings and nested `api_key` mode | 2 |
| §3.2 empty catalog or a named skipped provider fails startup; warnings toasted | 3 exits, 10 toasts |
| §4 tokens, startup, windows, flat `AppConfig` fields | 3 |
| §4.1 CLI and env scope | 3, toast in 10 |
| §5 retarget, §5.2 clamp and no per-model memory | 1, 8 |
| §5.1 and §7 image snapshot | 5 |
| §5.3 discovery generation | 7 |
| §5 fingerprint versus route name | 7, 8 |
| §6 wire format | 4, selected by 8 |
| §8 `/model`, §9 `/effort`, §10 status, settings, footer | 10 |
| §11 resume, rewind, compact, empty session | 6, 9 |
| §11.1 JSONL schema v3; usage sidecar stays 2 | 6 |
| §11.2 atomicity | 8 |
| §13 README | 11 |
