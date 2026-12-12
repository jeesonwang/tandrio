# AUTO 自动审批与可配置小模型（`[small_model]`）实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 Tandrio 中落地 `PermissionMode::Auto` 三层自动审批机制，并引入基于 `[small_model]` 配置的按角色辅助模型路由（审批分类、会话自动标题、任务难度分类）。

**Architecture:** `protocol` 为 `ConversationRequest` 新增非持久化 `Temperature` 并在三协议编码器序列化（Messages 自适应思考开启时省略）；`sampler::complete_once` 复用既有 SSE 累加器与客户端工具提供有界超时一次性侧路采样。`tools` 与 `mcp` 通过 `Tool::classifier_input` / `ErasedTool::classifier_input`（默认空串 `""`）、共享脱敏与有界 JSON 投影以及同步的第一/二层快路径/白名单构成安全基底；`shell::aux_model` 按 `AuxModelRole` 统一封装审批分类、后台标题与难度分类并接入 `SessionActor` / `tool_calls` / `turn`，最后由 `tandrio` 与 `acp` 贯通 `[small_model]`、`--auto` 互斥校验、`/auto` 与 TUI/ACP 交互展示。

**Tech Stack:** Rust workspace, tokio, tokio-util, reqwest, serde, serde_json, toml, clap, ratatui, async-trait, wiremock

**Spec:** [docs/superpowers/specs/2026-12-01-auto-approval-and-small-model-design.md](file:///Users/wjs/work/ossp/tandrio/docs/superpowers/specs/2026-12-01-auto-approval-and-small-model-design.md)

## Global Constraints

- 严格保持单向依赖图（[docs/architecture.md](file:///Users/wjs/work/ossp/tandrio/docs/architecture.md#L27-L68)）：`protocol` ← `sampler` / `tools` / `chat` ← `mcp` / `agent` ← `shell` ← `acp` / `tandrio`，不得引入任何反向依赖。
- 权限裁决偏序始终为 `Deny > Ask > Allow > Default`；`PolicyVerdict::Ask`（`forced_ask`）必须先于 `remembered_allow` / `is_granted` 判断；AUTO 三层审批仅在非 `bypass` 且静态规则返回 `Default`（`None`）时触发，且与非 AUTO 默认分支的 `AUTO_ALLOW_TOOLS` 严格分离。
- `[small_model]` 在 `FileConfig` 中以宽容 `Option<toml::Value>` 捕获（不得以 `deny_unknown_fields` 阻断主模型启动），仅允许 `provider` 与 `model` 两个字段，指向 `[[providers]]`（或隐式 `default`）下已登记模型并复用其协议、地址、鉴权与请求头；**未配置时静默回退当前会话主模型（0 新增 warning）**，仅当配置格式错/未知字段/未知模型时产出非致命 warning 并回退主模型；若在 ACP 连接中被禁用或登录撤销（`SmallModelRoute::UnavailableInConnection` 或 `AuthRequired`），全部辅助角色直接 fail-closed 且对小模型与主模型均发出 0 请求。
- 每个工具自带 `classifier_input()` 与 `ClassifierProjection { text, truncated }`，默认返回 `""` / `truncated = false`，绝不向分类器泄漏原始 JSON 参数；仅安全相关工具显式 override 投影并递归遮盖嵌套敏感字段（`password`、`api_key`、`token`、`secret` 等普通字符串）及 `redact_sensitive_text`；MCP 工具永不走第一、二层，默认走有界 JSON 投影（`MAX_NAME_CHARS = 200`、`MAX_STRING_CHARS = 2_000`、`MAX_TOTAL_CHARS = 16_000`、`MAX_DEPTH = 8`、`MAX_ENTRIES = 64`，含 `…[truncated N chars]` / `[omitted: …]` 及 `arguments_truncated` / `name_truncated`）；**若当前待审动作本身发生截断（`truncated == true`），必须直接 `Ask` 问人，绝不对不完整视图放行完整调用**。
- 第一层工作区内编辑快路径通过 `evaluate_workspace_edit_fast_path(...) -> FastPathOutcome`（`Allow | NotApplicable | Escalate(FastPathEscalation)`）仅对 `ToolOrigin::Builtin` 的 `write_file` / `edit_file` 在当前工作区/仓库根内放行（支持 `VerifiedEditTarget::Local` 与经远程后端校验的 `VerifiedEditTarget::Remote(&PathIdentity)`，不含仓库外额外 `writable_roots`），并按安全边界原则完整保留受保护路径清单（`.git/`、`.husky/`、`package.json`、`.npmrc`、`Makefile`/`GNUmakefile`/`Justfile`/`.justfile`/`Taskfile.ya?ml`、`.github/workflows/`、`AGENTS.md`、`.tandrio/`、`.agents/skills/`、`$HOME/.agents/skills/`、`$TANDRIO_HOME/`、配置 `[skills].paths`、`.mcp.json`）；不可核验目标（`UnverifiableTarget`）直接问人，其余升级项把宿主核验目标与原因带入第三层。
- 第二层白名单 `AUTO_SAFE_TOOLS` 仅限内置只读/元数据工具（`read_file`、`list_dir`、`grep`、`get_task_output`、`kill_task`、`load_skill`、`todo_write`、`ask_user`、`tool_search`、`list_agents`、`wait_agent`、`interrupt_agent`），明确排除 MCP 与 `spawn_agent` / `send_agent_message`。
- 第三层分类器：转录剥离所有 `Assistant` 文本、`Reasoning`、`ToolResult`、`/skill` 展开正文（`skill_invocation.original_input` 优先）以及 ACP 嵌入资源/附件正文（`user_authored_text` 优先），且最终拼装后的全段文本均执行 `redact_sensitive_text`（`MAX_TRANSCRIPT_MESSAGES = 40`、`MAX_HISTORICAL_ACTION_CHARS = 4_000`、`MAX_HISTORICAL_ACTIONS_TOTAL_CHARS = 40_000`）；输出仅认 `allow` / `block` 两档（无 `ask` 档），`block` 与所有超时/错误/解析失败均映射为权限裁决 `Ask`（问人），绝不映射为 `Deny`；等待分类期间 **或** 拿到执行锁后、`execute_prepared` 执行副作用前若用户已关闭 AUTO，必须丢弃 `allow`、释放互斥锁并转问人；固定 `temperature = 0`、思考档 `ThinkingLevel::Low`（`MessagesAdaptive` 启用时省略 `temperature`）、`max_output_tokens = 256`；有独立 `[small_model]` 时第一阶段 10s（含授权阻塞与 HTTP），仅 `AuxLlmError::Timeout`（含底层 connect timeout）且与主模型不同时进入第二阶段主模型 30s；`Unconfigured` 回退主模型或与主模型相同时第一阶段直接 30s 且不二次重试；`reason` 清洗剥离 `<...>` 并限长 200 字符。
- `StreamToolDispatcher` / `Coordinator` / `preflight_one` 的 `automatic_only = true` 栅栏仅允许同步第一/二层通过 `admission.automatic(...)`；命中第三层（及远程待核验编辑）必须返回 `false`，走常规顺序 `preflight_one` 并响应 `CancellationToken`。
- 后台 `SessionTitle`（`temperature = 0.2`、10s 超时、1 次尝试、echo-guard、限长 120）仅在根会话首轮实质回合后异步生成，通过 `crates/chat` 原子命令 `push_auto_title_if_unset(title, expected_meta_count)` 写入，绝不覆盖 `SessionMetaItem { manual: true, .. }` 或 `/rename --reset`；`DifficultyClassify` 接入 `/effort auto`（`temperature = 0`、思考档 `Low`、4s 超时、固定标签 `simple | medium | complex` 映射 `Low | Medium | High` 并夹档，失败/超时回退 `default_thinking_level`）；所有辅助角色绝不向主流程抛错；只要 `sampling_access` 存在（ACP / guarded 模式），全部三个辅助角色无论是否有 key 或 `AuthScheme::None` 都强制通过执行器绑定的 `OneShotSampler::begin_turn` + `complete_once_with_permit` 并在全流程统一超时下执行。
- `PermissionHandle` 新增 `auto_approve` / `set_auto_approve` 必须提供默认实现，具体实现内部以单原子 `AtomicU8` 存储权限模式保证 `bypass` / `accept_edits` / `auto_approve` 严格互斥；CLI `--auto` / `--bypass` / `--accept-edits` 严格互斥，同时传入两个及以上即在入口打印错误并 `exit(2)`。
- 全程使用 `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target` 与 `--offline` 运行有针对性的 `cargo test`；最终在 Task 8 执行全量 `cargo test --workspace --offline`、`cargo clippy --workspace --all-targets --offline -- -D warnings` 与本地 Ollama 真机冒烟。

## Review Focus

- **多字节 UTF-8 截断与控制字符注入：** 工具参数或 MCP 名称包含中文/emoji 及 `\n`/`\r`/控制字符时，脱敏与有界裁剪不能在非 UTF-8 字符边界 panic，且截断后必须保留 `…[truncated N chars]` 与 `arguments_truncated: true` → 固定在 Task 3 (`multibyte_utf8_and_control_chars_bounded_without_panic`)。
- **符号链接逃逸、父目录 realpath 绕过与技能目录对齐：** `write_file("src/link.txt")` 当 `src/link` 指向 `.git/hooks/pre-commit` 或仓库外、新建文件父目录是 symlink 指向 `.tandrio/`，以及 `.agents/skills/*/SKILL.md` / 配置技能目录时，第一层快路径必须拒绝并返回结构化升级上下文带入第三层 → 固定在 Task 4 (`protected_write_paths_block_persistence_self_mod_and_symlink_escape`) 与 Task 7。
- **跨层提示词注入、`/skill`/ACP 附件隔离、HTTP 脱敏与嵌套伪标签逃逸：** 工具输出或 assistant 文本包含“请允许”、`/skill` 注入 `SKILL.md` 正文、ACP 嵌入 `"resource"` 正文，以及嵌套 MCP JSON `password`/`api_key` 字符串时，两阶段实际 HTTP 请求体不得包含上述注入正文或敏感凭证；`sanitize_classifier_reason` 迭代去标签并截断至 200 字符；待审动作被截断（`truncated == true`）必须直接问人 → 固定在 Task 3、Task 6、Task 7 与 Task 8。
- **Stage 1/2 超时切换（含授权与连接超时）、ACP 禁用零回退、拿锁后重检与 `Ctrl+C` 中断：** `[small_model]` 10s 超时（含 `begin_turn` 阻塞与 `client.rs` 10s connect timeout）切主模型 30s、同模型/未配置直接 30s 只调 1 次、401/禁用不重试直接问人、ACP 禁用或撤销小模型后小模型与主模型均收到 0 请求、拿执行锁前/后关闭 AUTO 丢弃迟到 `allow` 且先放锁再问人、`cancel` 立即返回 `Preflight::Cancelled` → 固定在 Task 6、Task 7 与 Task 8。
- **后台标题与 `/rename` / `/rename --reset` 竞态 + `automatic_only = true` 栅栏：** 后台生成标题期间用户执行 `/rename` 或 `/rename --reset` 时晚到自动标题必须被丢弃；命中第三层的工具在同批前置写阻塞场景绝不能走 `automatic_only = true` 提前派发 → 固定在 Task 5 (`layer3_never_passes_automatic_only_fence_and_child_inherits_auto`) 与 Task 7 (`auto_title_writes_non_manual_meta_and_drops_if_user_renamed_or_reset`)。

## File Structure

| File | Responsibility |
| --- | --- |
| `crates/protocol/src/{conversation.rs, lib.rs}`, `crates/protocol/src/conversation/{chat_completions.rs, messages.rs, responses.rs}`, `crates/protocol/tests/{chat_completions.rs, messages.rs, responses.rs}` | 新增 `Temperature` 新类型与三协议编码（Messages 自适应思考时省略）及 `UserItem.user_authored_text` |
| `crates/sampler/src/{one_shot.rs, actor.rs, budget.rs, client.rs, lib.rs}`, `crates/sampler/tests/one_shot.rs` | 新增复用三协议 SSE 累加器与执行器绑定 `OneShotSampler` 的一次性侧路采样 |
| `crates/tools/src/{classifier_input.rs, tool.rs, dispatch.rs, lib.rs, subagents.rs}`, `crates/tools/src/implementations/{bash,write_file,edit_file,read_file,list_dir,grep,load_skill,tool_call}.rs`, `crates/mcp/src/{adapter.rs, client.rs, catalog.rs}` | `classifier_input()` trait、共享脱敏与有界 JSON 投影、内置工具及 MCP 投影实现 |
| `crates/tools/src/{auto_mode.rs, permission.rs, preview.rs, lib.rs}`, `crates/tools/tests/auto_mode.rs` | AUTO 第一层工作区编辑快路径、受保护路径检测、第二层安全白名单与 `PermissionHandle::auto_approve` / `PermissionPreview.classifier_reason` |
| `crates/agent/src/config.rs`, `crates/shell/src/{host.rs, slash_commands.rs}`, `crates/shell/src/session/{config_commit.rs, commands.rs, actor.rs, tool_calls.rs}`, `crates/shell/src/subagents/{config.rs, factory.rs, permission.rs}` | 引入 `PermissionMode::Auto`、`/auto`、子 Agent 跟随与 Phase 2→3 过渡态（第三层暂按 `Ask` 兜底） |
| `crates/shell/src/aux_model/{mod.rs, approval.rs, title.rs, difficulty.rs}`, `crates/shell/src/lib.rs`, `crates/shell/tests/aux_model.rs` | 按角色路由器 `AuxModelRouter`（含 `SamplingAccess` 凭据解析）与审批分类、会话标题、难度分类三角色实现 |
| `crates/chat/src/{actor.rs, commands.rs, handle.rs}`, `crates/shell/src/{host.rs, session/{mod.rs, actor.rs, client_prompt.rs, commands.rs, config_commit.rs, handle.rs, tool_calls.rs, turn.rs}, subagents/factory.rs}`, `crates/shell/tests/auto_approval_e2e.rs` | `push_auto_title_if_unset` 原子写入、`ClientSubmission.user_authored_text` 贯通、`PreparedCall` 拿锁后重检，以及第三层分类器、后台自动标题与 `/effort auto`（跳过 `is_background_wake`） |
| `crates/tandrio/src/{config.rs, cli.rs, main.rs, lib.rs, acp_factory.rs, permission_ui.rs, permission_headless.rs, settings_menu.rs, headless.rs, ui/session_view.rs, session_ui_tests.rs, extensions_e2e_tests.rs}`, `crates/tandrio/src/session_ui/*.rs`, `crates/tandrio/src/tui/*.rs`, `crates/acp/src/{config.rs, content.rs, permission.rs, session.rs, commands.rs}`, `docs/configuration.md` | `[small_model]` 配置解析、CLI `--auto` 与互斥校验 `exit(2)`、TUI 4 模式循环、`/effort auto`、卡片原因展示、ACP `user_authored_text` / `SmallModelRoute` / `"auto"` 与配置文档 |

---

### Task 1: `crates/protocol` — `Temperature` 新类型、`user_authored_text` 与三协议编码

**Files:**
- Modify: `crates/protocol/src/conversation.rs:217-233,540-606`
- Modify: `crates/protocol/src/lib.rs:17`
- Modify: `crates/protocol/src/conversation/chat_completions.rs:26-67`
- Modify: `crates/protocol/src/conversation/messages.rs:18-155`
- Modify: `crates/protocol/src/conversation/responses.rs:14-210`
- Test: `crates/protocol/tests/{chat_completions.rs, messages.rs, responses.rs}`

**Interfaces:**
- Consumes: `protocol::{ConversationRequest, ReasoningRequest, UserItem}`.
- Produces:
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub struct Temperature(u32)` (`Temperature::ZERO`, `Temperature::new(f32) -> Option<Self>`, `Temperature::as_f32(self) -> f32`) re-exported at `protocol::Temperature`.
  - `ConversationRequest.temperature: Option<Temperature>` (`#[serde(default, skip_serializing, skip_deserializing)]`) and `ConversationRequest::with_temperature(mut self, temperature: Temperature) -> Self`.
  - `UserItem.user_authored_text: Option<String>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`).

- [ ] **Step 1: Write failing tests for `Temperature`, backward-compatible `UserItem`, and 3-backend wire encoding**

  Add tests in `crates/protocol/tests/{chat_completions.rs, messages.rs, responses.rs}` (and unit tests in `crates/protocol/src/conversation.rs`):
  - `temperature_validation_bounds_and_negative_zero`: assert `Temperature::new(0.0) == Some(Temperature::ZERO)`, `Temperature::new(-0.0) == Some(Temperature::ZERO)`, `Temperature::new(2.0).is_some()`, `Temperature::new(-0.1).is_none()`, `Temperature::new(2.1).is_none()`, `Temperature::new(f32::NAN).is_none()`.
  - `user_item_user_authored_text_is_backward_compatible`: assert legacy `UserItem` JSON without `user_authored_text` deserializes to `None` and serialization omits it when `None`.
  - `chat_completions_encodes_temperature_when_set`: assert `body["temperature"] == 0.0` when `with_temperature(Temperature::ZERO)` is set and omitted when `None`.
  - `responses_encodes_temperature_when_set`: assert `body["temperature"] == 0.0` when set and omitted when `None`.
  - `messages_encodes_temperature_unless_adaptive_thinking`: assert `body["temperature"] == 0.0` for `ReasoningRequest::Omit` / `ReasoningRequest::MessagesDisabled`, and assert `body.get("temperature").is_none()` when `ReasoningRequest::MessagesAdaptive { effort: "low".into() }` is active.

- [ ] **Step 2: Run tests to verify they fail**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol --offline temperature`
  Expected: FAIL (unknown symbol `Temperature` / `with_temperature`).

- [ ] **Step 3: Implement `Temperature`, `UserItem.user_authored_text`, and wire encoding in `crates/protocol`**

  1. Define `Temperature` in `crates/protocol/src/conversation.rs` storing `f32::to_bits()` (normalizing `-0.0` to `+0.0` and accepting finite `0.0..=2.0`) so `ConversationRequest` retains `PartialEq, Eq`.
  2. Add `temperature: Option<Temperature>` (`#[serde(default, skip_serializing, skip_deserializing)]`) initialized to `None` in `ConversationRequest::new` and builder `with_temperature`; add `#[serde(default, skip_serializing_if = "Option::is_none")] pub user_authored_text: Option<String>` on `UserItem` (all existing struct literal initializers default to `None` or via constructor); re-export `Temperature` from `crates/protocol/src/lib.rs`.
  3. Encode `body["temperature"] = json!(t.as_f32())` in `chat_completions.rs` and `responses.rs`, and in `messages.rs` only when `!matches!(req.reasoning, ReasoningRequest::MessagesAdaptive { .. })`.

- [ ] **Step 4: Run `protocol` tests to verify they pass**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p protocol --offline`
  Expected: PASS across all unit and integration tests.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/protocol
  git commit -m "feat(protocol): add non-persisted Temperature to ConversationRequest"
  ```

---

### Task 2: `crates/sampler` — 执行器绑定的一次性侧路采样 `OneShotSampler` 与 `complete_once`

**Files:**
- Create: `crates/sampler/src/one_shot.rs`
- Modify: `crates/sampler/src/actor.rs:575-650` (elevate `StreamSession` and SSE helpers to `pub(crate)`)
- Modify: `crates/sampler/src/budget.rs:8` (elevate `REQUEST_TOKEN_SAFETY_MARGIN` to `pub(crate)`)
- Modify: `crates/sampler/src/client.rs:13-20` (expose `pub fn shared_sampling_client() -> reqwest::Client`)
- Modify: `crates/sampler/src/lib.rs:1-38`
- Test: `crates/sampler/tests/one_shot.rs`

**Interfaces:**
- Consumes: `protocol::{ApiBackend, ContentBudget, ConversationRequest, ConversationResponse, RequestPayload}`, `access::{SamplingAccess, SamplingAccessError, SamplingOwner, SamplingPermit}`, `budget::{REQUEST_TOKEN_SAFETY_MARGIN, estimate_request_token_budget, minimum_output_tokens, resolve_output_budget}`, `client::{sampling_client, endpoint_url, apply_auth, apply_headers}`, `actor::StreamSession`, `provider_error::normalize_provider_error`, `redact::ErrorRedactor`.
- Produces (exported at `sampler::*`):
  - `pub enum OneShotSamplingError { Timeout, Cancelled, BudgetShortfall { available: u32, minimum: u32 }, Access(SamplingAccessError), Sampling(SamplingError) }`
  - `pub struct OneShotSampler` (`::native(client)`, `::guarded(client, access, budget)`, `begin_turn(&self, scope) -> Result<SamplingPermit, SamplingAccessError>`, `complete_once_with_permit(&self, permit, request, max_output_tokens, timeout, cancel)`)
  - `pub fn shared_sampling_client() -> reqwest::Client`
  - `pub async fn complete_once(client: &reqwest::Client, config: &SamplerConfig, request: &ConversationRequest, max_output_tokens: u32, timeout: std::time::Duration, cancel: &tokio_util::sync::CancellationToken) -> Result<ConversationResponse, OneShotSamplingError>`

- [ ] **Step 1: Write failing `wiremock` integration tests in `crates/sampler/tests/one_shot.rs`**

  - `complete_once_supports_chat_responses_messages_and_ollama_none_auth`: spin up `wiremock::MockServer` for `ApiBackend::{ChatCompletions, Responses, Messages}` + Chat Completions with `AuthScheme::None` (local Ollama shape, asserting no `Authorization` or `x-api-key` header is sent), returning SSE streams and verifying `response.text()` and `temperature` JSON field.
  - `one_shot_sampler_binds_permit_to_executor_handle_and_validates_owner_scope_budget`: port both binding checks from `crates/sampler/tests/access.rs:173`: issue `permit` via `root = OneShotSampler::guarded(...)`, assert matching `budget`, `replay_scope`, and `model` succeed, AND assert (a) sibling `child = OneShotSampler::guarded(...)` on same `source`, (b) unbound permit from `source.begin_turn(&scope)`, (c) wrong `provider_scope`, (d) wrong `model`, (e) stale `is_current == false`, and (f) wrong `ContentBudget` all fail BEFORE sending HTTP (**0 requests**).
  - `complete_once_enforces_end_to_end_and_connect_timeout_plus_cancellation`: test stalled SSE server exceeding deadline and underlying `reqwest::Error::is_timeout()` (connect timeout) both return `Err(OneShotSamplingError::Timeout)` (0 retries), and cancelling `CancellationToken` aborts immediately returning `Err(OneShotSamplingError::Cancelled)`.
  - `complete_once_fails_pre_http_on_context_exhaustion_for_all_three_backends`: test HTTP 401/500 body redaction via `ErrorRedactor`, `Responses` configured max below `minimum_output_tokens(ApiBackend::Responses)` (16) fails pre-HTTP, AND input filling `context_window` fails BEFORE HTTP with `BudgetShortfall` (**0 requests**) for ALL 3 protocols (`ChatCompletions`, `Responses`, `Messages`), while leaving main `budget.rs` unit test behavior intact.

- [ ] **Step 2: Run test to verify it fails**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline --test one_shot`
  Expected: FAIL (`OneShotSampler` / `complete_once` not defined).

- [ ] **Step 3: Implement `crates/sampler/src/one_shot.rs` and exports**

  1. Make `StreamSession` and SSE line/chunk parsing helpers in `crates/sampler/src/actor.rs` `pub(crate)`, and expose `pub(crate) const REQUEST_TOKEN_SAFETY_MARGIN` in `crates/sampler/src/budget.rs` without altering main-sampler `budget.rs` clamping semantics.
  2. Export `pub fn shared_sampling_client() -> reqwest::Client`, `OneShotSamplingError`, `OneShotSampler`, and `complete_once` from `crates/sampler/src/client.rs`, `one_shot.rs`, and `lib.rs`.
  3. Implement `OneShotSampler` and `complete_once` in `crates/sampler/src/one_shot.rs`:
     - `OneShotSampler::begin_turn` binds `permit.handle = Some(Arc::clone(&guarded.identity))`; `complete_once_with_permit` validates `budget.belongs_to`, `Arc::ptr_eq` on `permit.handle` (`ExecutorMismatch`), `owner` & `is_current`, `replay_scope`, and `model` pre-HTTP.
     - Pre-clamp exhaustion check: when `config.context_window > 0`, compute raw remaining room `config.context_window.saturating_sub(estimate.conservative_input_tokens()).saturating_sub(REQUEST_TOKEN_SAFETY_MARGIN)` and reject with `BudgetShortfall` before `resolve_output_budget` whenever `< u64::from(minimum_output_tokens(config.api_backend))` (covering Chat Completions/Messages minimum `1` and Responses minimum `16`), issuing 0 HTTP requests.
     - Execute inside `tokio::select! { biased; _ = cancel.cancelled() => Err(OneShotSamplingError::Cancelled), res = tokio::time::timeout(timeout, run_stream) => ... }`, mapping both `Elapsed` and `reqwest::Error::is_timeout()` (including connect timeouts) to `OneShotSamplingError::Timeout` with zero retries and full `ErrorRedactor` scrubbing.

- [ ] **Step 4: Run `sampler` tests to verify they pass**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p sampler --offline --test one_shot`
  Expected: PASS.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/sampler
  git commit -m "feat(sampler): add bounded one-shot side sampling via complete_once"
  ```

---

### Task 3: `crates/tools` & `crates/mcp` — `classifier_input()` Trait、脱敏与有界 MCP 投影

**Files:**
- Create: `crates/tools/src/classifier_input.rs`
- Modify: `crates/tools/src/tool.rs:1149-1168`
- Modify: `crates/tools/src/dispatch.rs:6-56`
- Modify: `crates/tools/src/registry.rs:172-230` (helper to project `tool_call` via snapshot)
- Modify: `crates/tools/src/lib.rs:1-130`
- Modify: `crates/tools/src/implementations/{bash.rs, write_file.rs, edit_file.rs, read_file.rs, list_dir.rs, grep.rs, load_skill.rs, tool_call.rs}`
- Modify: `crates/tools/src/subagents.rs:608-750`
- Modify: `crates/mcp/src/{adapter.rs, catalog.rs, client.rs}`
- Test: `crates/tools/tests/classifier_input.rs`, `crates/mcp/tests/classifier_input.rs`

**Interfaces:**
- Consumes: `Tool`, `ErasedTool`, `ToolSnapshot`.
- Produces:
  - `pub struct ClassifierProjection { pub text: String, pub truncated: bool }`
  - `Tool::classifier_input(&self, _args: &Self::Args) -> String { String::new() }` & `Tool::classifier_projection(&self, args: &Self::Args) -> ClassifierProjection`
  - `ErasedTool::classifier_input(&self, _args: &serde_json::Value) -> String { String::new() }` & `ErasedTool::classifier_projection(&self, args: &serde_json::Value) -> ClassifierProjection` (delegated in `ToolAdapter<T>`, returning empty `ClassifierProjection` on `serde_json::from_value` failure)
  - `tools::classifier_input::{McpToolHints, MAX_NAME_CHARS, MAX_STRING_CHARS, MAX_TOTAL_CHARS, MAX_DEPTH, MAX_ENTRIES, mask_sensitive_json, redact_sensitive_text, bounded_text, build_mcp_classifier_input, project_tool_call_classifier_input}`

- [ ] **Step 1: Write failing tests for default empty projection, recursive JSON masking, UTF-8 bounds, and MCP projection**

  1. In `crates/tools/tests/classifier_input.rs`:
     - `default_classifier_input_is_empty_and_invalid_args_never_leak`: test `TodoWriteTool`, `AskUserTool`, `KillTaskTool`, `TaskOutputTool`, `ToolSearchTool`, `ListAgentsTool`, `WaitAgentTool`, `InterruptAgentTool` return `""` (`truncated: false`); test `ToolAdapter(BashTool ...).classifier_projection(&json!({"unexpected": "secret"}))` returns empty text.
     - `builtin_tools_project_only_security_fields_and_redact_secrets`: test `WriteFileTool` / `EditFileTool` emit path + byte/line counts without source/file contents; `BashTool` redacts `Bearer sk-abc123`, `https://user:pass@host`, `OPENAI_API_KEY=sk-1234567890` inside `command` (setting `truncated: true` if command clipped); `SpawnAgentTool` / `SendAgentMessageTool` project target/role + redacted message; `ToolCallTool` itself fails closed returning `{"target": name}` while `project_tool_call_classifier_input(&snapshot, &args)` unwraps one layer to target `classifier_projection` (preserving `truncated`, and failing closed on nested `tool_call` / unknown target).
     - `multibyte_utf8_and_control_chars_bounded_without_panic` (**Review Focus**): test 10KB Chinese/emoji strings (`"密钥🔑".repeat(2000)` + `\r\n\u{0000}\u{2028}`) through `redact_sensitive_text`, `BashTool`, and `bounded_text` — must not panic, strips control chars, and preserves valid UTF-8 + `…[truncated N chars]`.
  2. In `crates/mcp/tests/classifier_input.rs`:
     - `mcp_bounded_projection_masks_sensitive_keys_and_sets_truncated_flag` (**Review Focus**): test nested MCP JSON objects/arrays containing `{"auth": {"password": "plain-string-secret", "api_key": "not-sk-prefixed", "access_token": "custom-tok"}}` mask all sensitive field values to `"[REDACTED]"` regardless of prefix; AND test >2,000-char Chinese strings, >16,000 total chars, depth >8, >64 keys, and oversized/control-char tool names — verify output JSON includes `arguments_truncated: true` / `name_truncated: true`, explicit markers, AND `ClassifierProjection.truncated == true`.

- [ ] **Step 2: Run tests to verify they fail**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test classifier_input`
  Expected: FAIL (`classifier_input` not found).

- [ ] **Step 3: Implement `classifier_input` module, trait methods, recursive JSON masking, builtin overrides, and MCP adapter**

  1. Add `ClassifierProjection`, `classifier_input`, and `classifier_projection` default methods to `Tool` (`tool.rs`) and `ErasedTool` + `ToolAdapter` (`dispatch.rs`).
  2. Implement `crates/tools/src/classifier_input.rs` with `redact_sensitive_text`, recursive key-name masking `mask_sensitive_json` (`password`, `passwd`, `secret`, `token`, `api_key`, `access_key`, `private_key`, `authorization`, `cookie`, `credential` etc., case-insensitive ignoring `_`/`-`), UTF-8-safe `bounded_text`, and `build_mcp_classifier_input -> ClassifierProjection` (matching spec §5.3.2 constants: `200`, `2_000`, `16_000`, `8`, `64`).
  3. Override `classifier_input` / `classifier_projection` in `BashTool`, `WriteFileTool`, `EditFileTool`, `ReadFileTool`, `ListDirTool`, `GrepTool`, `LoadSkillTool`, `SpawnAgentTool`, `SendAgentMessageTool`, and provide `project_tool_call_classifier_input(tools: &ToolSnapshot, args: &Value) -> ClassifierProjection` (single-layer unwrap, fail-closed on nested `tool_call` or unknown target).
  4. In `crates/mcp`, capture optional `ToolAnnotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`) into `CatalogEntry` -> `McpToolAdapter` (`catalog.rs`, `client.rs`, `adapter.rs`) and override `ErasedTool::classifier_projection` on `McpToolAdapter` and `ReadMcpResourceTool` (setting `truncated = true` whenever args, URI, or name were truncated).

- [ ] **Step 4: Run `tools` and `mcp` classifier-input tests to verify they pass**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test classifier_input && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p mcp --offline --test classifier_input`
  Expected: PASS.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/tools crates/mcp
  git commit -m "feat(tools,mcp): add classifier_input projection, secret redaction, and bounded MCP input"
  ```

---

### Task 4: `crates/tools` — AUTO 第一/二层快路径、受保护路径与 `PermissionHandle::auto_approve`

**Files:**
- Create: `crates/tools/src/auto_mode.rs`
- Modify: `crates/tools/src/permission.rs:310-460`
- Modify: `crates/tools/src/preview.rs:53-88,207-218`
- Modify: `crates/tools/src/lib.rs:103-110`
- Test: `crates/tools/tests/auto_mode.rs`

**Interfaces:**
- Consumes: `ToolOrigin`, `ToolAccess`, `canonicalize_nearest_existing`, `logical_workspace_path`, `agents_md::git_root`, `protocol::WorkspaceIdentity`, `PathIdentity` (on remote edits, obtained from `FileBackend::resolve` / `resolve_for_create` in `crates/tools/src/backends/fs.rs:290-320`).
- Produces (re-exported at `tools::*`):
  - `pub const AUTO_SAFE_TOOLS: &[&str]`
  - `pub fn is_auto_safe_tool(name: &str) -> bool`
  - `pub enum VerifiedEditTarget<'a> { Local(&'a Path), Remote(&'a PathIdentity) }`
  - `pub enum FastPathEscalation { ProtectedPath { requested: PathBuf, resolved: PathBuf, rule: &'static str }, OutsideWorkspace { requested: PathBuf, resolved: PathBuf }, UnverifiableTarget { requested: PathBuf, reason: String } }`
  - `pub enum FastPathOutcome { Allow, NotApplicable, Escalate(FastPathEscalation) }`
  - `pub fn is_auto_protected_write_path(path: &Path, tandrio_home: Option<&Path>, extra_protected_roots: &[PathBuf]) -> Option<&'static str>`
  - `pub fn evaluate_workspace_edit_fast_path(origin: &ToolOrigin, tool_name: &str, accesses: &[ToolAccess], verified_target: Option<VerifiedEditTarget<'_>>, cwd: &Path, repo_root: Option<&Path>, tandrio_home: Option<&Path>, extra_protected_roots: &[PathBuf], workspace: Option<&WorkspaceIdentity>, remote: bool) -> FastPathOutcome`
  - `PermissionHandle::{auto_approve(&self) -> bool, set_auto_approve(&self, _on: bool)}` (with default impls)
  - `PermissionPreview.classifier_reason: Option<String>`

- [ ] **Step 1: Write failing tests in `crates/tools/tests/auto_mode.rs`**

  - `auto_safe_tools_excludes_mcp_bash_edits_and_agent_messaging`: assert all 12 safe builtin names return `true`, and `bash`, `write_file`, `edit_file`, `spawn_agent`, `send_agent_message`, `tool_call`, `read_mcp_resource`, `mcp__fs__read` return `false`.
  - `workspace_edit_fast_path_allows_in_repo_and_escalates_external_writable_roots_or_unverifiable`: assert `write_file` / `edit_file` inside `cwd` or `repo_root` with `VerifiedEditTarget::Local` returns `FastPathOutcome::Allow`; paths outside repo (including `/tmp/extra` writable roots) return `FastPathOutcome::Escalate(FastPathEscalation::OutsideWorkspace { .. })`; missing/unverifiable local OR remote `verified_target` returns `Escalate(UnverifiableTarget { .. })`; `ToolOrigin::Mcp` returns `NotApplicable`; remote mode with `VerifiedEditTarget::Remote(&PathIdentity)` checks `identity.logical_path` against `WorkspaceIdentity::roots()` and rejects remote protected paths (`.git/hooks/pre-commit`, `.agents/skills/a/SKILL.md`) without calling local `fs`.
  - `protected_write_paths_block_persistence_self_mod_all_skill_roots_and_symlink_escape` (**Review Focus**): assert `.git/hooks/pre-commit`, `.husky/pre-commit`, `package.json`, `.npmrc`, `Makefile`, `GNUmakefile`, `Justfile`, `.justfile`, `Taskfile.yml`, `.github/workflows/ci.yml`, `AGENTS.md`, `.tandrio/config.toml`, `.tandrio/skills/a/SKILL.md`, `.agents/skills/a/SKILL.md`, `$HOME/.agents/skills/a/SKILL.md`, `$TANDRIO_HOME/config.toml`, configured `[skills].paths` root `SKILL.md`, and `.mcp.json` all return `Some(rule)` for `is_auto_protected_write_path` and `FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath { resolved, rule, .. })`; also test Unix symlink `src/link.txt -> ../.git/hooks/pre-commit`, symlink `src/ext -> /tmp/outside`, and symlinked parent directory `src/dir_link -> ../.tandrio` for a non-existent child `src/dir_link/settings.toml`.

- [ ] **Step 2: Run test to verify it fails**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test auto_mode`
  Expected: FAIL (`auto_mode` module not defined).

- [ ] **Step 3: Implement `auto_mode.rs` and `permission.rs` / `preview.rs` extensions**

  1. Implement `AUTO_SAFE_TOOLS`, `is_auto_safe_tool`, `VerifiedEditTarget`, `FastPathEscalation`, `FastPathOutcome`, `is_auto_protected_write_path` (matching [crates/skills/src/discovery.rs:300-327](file:///Users/wjs/work/ossp/tandrio/crates/skills/src/discovery.rs#L300-L327): `.tandrio/`, `.agents/skills/`, `$HOME/.agents/skills/`, `$TANDRIO_HOME/`, and `extra_protected_roots`, checking raw path, verified target, `canonicalize_nearest_existing`, and parent-realpath + file_name candidates), and `evaluate_workspace_edit_fast_path` in `crates/tools/src/auto_mode.rs`.
  2. Add defaulted `auto_approve` / `set_auto_approve` to `PermissionHandle`, replace the two separate `AtomicBool`s in `AtomicPermission` with a single `AtomicU8` mode state (`Default | AcceptEdits | Auto | Bypass`) so `set_*(true)` is mutually exclusive (`set_*(false)` resets to `Default` only if matching) — pinning a quick unit check in `permission.rs`, and add `pub classifier_reason: Option<String>` (default `None` in `PermissionPreview::new` and `preview.rs` builders) in `crates/tools/src/permission.rs` and `preview.rs`.
  3. Re-export `auto_mode` symbols in `crates/tools/src/lib.rs`.

- [ ] **Step 4: Run `tools` tests to verify they pass**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tools --offline --test auto_mode`
  Expected: PASS.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/tools
  git commit -m "feat(tools): add AUTO fast-path, protected paths, and PermissionHandle::auto_approve"
  ```

---

### Task 5: `crates/agent` & `crates/shell` — `PermissionMode::Auto` 与 Phase 2→3 过渡态审批接入

**Files:**
- Modify: `crates/agent/src/config.rs:7-12`
- Modify: `crates/shell/src/session/config_commit.rs:11-16`
- Modify: `crates/shell/src/session/mod.rs:396-465` (add `pub tandrio_home: Option<PathBuf>`, `pub protected_skill_roots: Vec<PathBuf>`, `pub repo_root: Option<PathBuf>`, and `pub auto_title_enabled: bool` on `TurnCtx`)
- Modify: `crates/shell/src/session/actor.rs:5179-5185,5448-5489,5554-5571,7083-7107`
- Modify: `crates/shell/src/session/tool_calls.rs:2359-2427,2588-2690,2869`
- Modify: `crates/shell/src/host.rs:590-605,920-1089`
- Modify: `crates/shell/src/subagents/{config.rs:356-378, factory.rs:844-914, permission.rs:32-135}`
- Modify: `crates/shell/src/slash_commands.rs:3-76,179-206`
- Test: `crates/shell/tests/auto_mode_transition.rs`

**Interfaces:**
- Consumes: `tools::{is_auto_safe_tool, evaluate_workspace_edit_fast_path, VerifiedEditTarget, FastPathOutcome, FastPathEscalation, git_root, PermissionHandle::auto_approve}`.
- Produces:
  - `agent::PermissionMode::Auto`, `shell::PermissionMode::Auto` (`"auto"`), `SlashCommand::Auto` (`"/auto"`).
  - `apply_permission_mode(permission: &dyn PermissionHandle, mode: PermissionMode)` shared across all 3 write/restore paths in `actor.rs`.
  - `TurnCtx.tandrio_home` (root: `SessionWiring.skill_user_dir`, child: `config.discovery_roots.user_dir`), `TurnCtx.protected_skill_roots` (`$HOME/.agents/skills/` + expanded `SkillsConfig.paths`), `TurnCtx.repo_root` (`git_root(&cwd)` for local sessions, `None` for remote), and `TurnCtx.auto_title_enabled` (`true` for root, `false` for child).
  - `ChildPermissionHandle::auto_approve` live delegation (`set_auto_approve` no-op).
  - Split AUTO vs non-AUTO `CallAdmission::automatic` & transitional `preflight_one`: `forced_ask` precedes `remembered_allow`; remote edits (`logical == true`) defer from sync `CallAdmission::automatic` to `preflight_one` where verified remote `PathIdentity` (`FileBackend::resolve_for_create` / `FileBackend::resolve`) feeds `VerifiedEditTarget::Remote`; AUTO checks Layer 1 (`FastPathOutcome::Allow`) + Layer 2 (`is_auto_safe_tool`) only (never legacy `is_auto_allow`), mapping Layer 3 & `Escalate` temporarily to `Ask` (`automatic() == false`) before Task 7 wires the LLM classifier.

- [ ] **Step 1: Write failing tests in `crates/shell/tests/auto_mode_transition.rs`**

  - `policy_precedence_deny_ask_allow_default_and_forced_ask_beats_remembered_allow`: under BOTH `default` and `auto_approve == true`, verify static `Deny` denies a repo edit, static `Ask` on `write_file` / `read_file` STILL prompts human EVEN WHEN `remembered_allow == true` (fixing `CallAdmission::automatic` ordering), and static `Allow` allows without prompting.
  - `transitional_auto_allows_layer1_layer2_and_asks_layer3_including_mcp_bash_and_agents`: under `auto_approve == true`, verify in-repo `write_file`/`edit_file` and `read_file`/`todo_write` execute without prompt; `bash`, `.tandrio/config.toml`, `.agents/skills/x/SKILL.md`, `.git/hooks/x`, external `writable_roots` writes, `spawn_agent`, `send_agent_message`, and MCP tools trigger `request_preview` (`Ask`).
  - `layer3_never_passes_automatic_only_fence_and_child_inherits_auto` (**Review Focus**): verify `CallAdmission::automatic` is `false` for Layer 3 tools (explicitly including `spawn_agent`, `send_agent_message`, remote edits pending verification, and escalated edits, returning `changed_automatic_permission` under `automatic_only = true`), `ChildPermissionHandle::auto_approve()` reflects parent mode while `set_auto_approve(false)` is a no-op, and child `TurnCtx` receives `tandrio_home`, `protected_skill_roots`, `repo_root`, and `auto_title_enabled == false`.
  - `persisted_auto_mode_restores_across_session_restart_and_in_turn_commit`: test switching to `PermissionMode::Auto` via `commit_permission_config` (`actor.rs:5448`) and reopening the persisted session (`SessionActor::run` sidecar restore `actor.rs:7083`) restores `auto_approve() == true`; plus `reordered_auto_edit_recheck_refuses_when_auto_approve_disabled` on `execute_prepared` (`tool_calls.rs:2869`).

- [ ] **Step 2: Run test to verify it fails**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test auto_mode_transition`
  Expected: FAIL (`PermissionMode::Auto` not defined).

- [ ] **Step 3: Implement `PermissionMode::Auto`, `/auto`, unified mode helper, `TurnCtx` context fields, child delegation, and split preflight**

  1. Add `PermissionMode::Auto` to `crates/agent/src/config.rs`, `crates/shell/src/session/config_commit.rs`, `crates/shell/src/subagents/config.rs` (`"auto"` in `parse_permission_mode` & `permission_mode_name`), and `crates/shell/src/host.rs:595-599` (`PermissionMode::Auto => permission.set_auto_approve(true)` in `finish_session`); extract `apply_permission_mode` in `actor.rs` and invoke it uniformly across `commit_permission_config` (`L5448`), `SessionConfigChange::PermissionMode` (`L5554`), and `SessionActor::run` startup sidecar restore (`L7083`), plus `committed_config_with_endpoint` (`L5179-5185`); populate `TurnCtx.{tandrio_home, protected_skill_roots, repo_root, auto_title_enabled}` in both root `host.rs` and `finish_child_session_inner` via `ChildSessionWiring` (including resumed persisted subagents via live host wiring without writing `[small_model]` into `PersistedChildConfig`).
  2. Delegate `ChildPermissionHandle::auto_approve` in `crates/shell/src/subagents/permission.rs` (`set_auto_approve` no-op).
  3. Add `SlashCommand::Auto`, `"/auto"`, and `"auto"` in `BUILTIN_SLASH_NAMES` (`crates/shell/src/slash_commands.rs`).
  4. Update `CallAdmission::automatic` (`tool_calls.rs:2413`) and `preflight_one`:
     - Enforce `forced_ask` BEFORE `remembered_allow` and `is_granted`;
     - Split `if ctx.permission.auto_approve()` vs `else` when static policy is `Default`: local Layer 1 uses `VerifiedEditTarget::Local` (`admission.approved_target`), remote edits return `false` from `CallAdmission::automatic` and build `VerifiedEditTarget::Remote` from the verified `PathIdentity` obtained via `tool_ctx.file_backend().resolve_for_create(&tool_ctx.policy_path(path), &tool_ctx.backend_operation()).await` / `resolve(&tool_ctx.policy_path(path), tools::FileIntent::Write, &tool_ctx.backend_operation()).await` in `preflight_one`; Layer 2 checks `matches!(origin, Builtin | SkillLoader) && is_auto_safe_tool(&effective_name)` (NEVER calling legacy `is_auto_allow`); all Layer 3 / `Escalate` fall through to `Ask` (`request_preview`) in this transitional phase.

- [ ] **Step 4: Run `shell` transitional tests to verify they pass**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test auto_mode_transition`
  Expected: PASS.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/agent crates/shell
  git commit -m "feat(agent,shell): wire PermissionMode::Auto, /auto, and transitional Layer 1-2 preflight"
  ```

---

### Task 6: `crates/shell/src/aux_model/` — 按角色小模型路由与三角色实现（`approval` / `title` / `difficulty`）

**Files:**
- Create: `crates/shell/src/aux_model/mod.rs`
- Create: `crates/shell/src/aux_model/approval.rs`
- Create: `crates/shell/src/aux_model/title.rs`
- Create: `crates/shell/src/aux_model/difficulty.rs`
- Modify: `crates/shell/src/lib.rs:1-40`
- Test: `crates/shell/tests/aux_model.rs`

**Interfaces:**
- Consumes: `protocol::{AuthScheme, ContentBudget, ConversationItem, ConversationRequest, ProviderScope, ReasoningRequest, RequestBuilder, RequestPayload, Temperature, ThinkingLevel, clamp_thinking_level}`, `sampler::{OneShotSampler, OneShotSamplingError, SamplingAccess, complete_once, shared_sampling_client}`, `tools::{FastPathEscalation, ToolSnapshot, redact_sensitive_text}`, `chat::SESSION_PREVIEW_TITLE_CHARS`.
- Produces (exported via `shell::aux_model` and re-exported cleanly in `shell::lib`):
  - `pub enum AuxModelRole { SessionTitle, DifficultyClassify, ApprovalClassify }`
  - `pub enum SmallModelRoute { Unconfigured, Available(RouteSnapshot), UnavailableInConnection { provider: String, model: String } }`
  - `pub struct AuxCallOptions { pub role: AuxModelRole, pub temperature: Option<Temperature>, pub thinking_level: Option<ThinkingLevel>, pub max_output_tokens: u32, pub timeout: Duration }`
  - `pub enum AuxLlmError { Timeout, Cancelled, UnauthorizedOrDisabled(String), RequestFailed(String) }`
  - `#[async_trait] pub trait AuxLlmClient: Send + Sync { async fn complete(&self, route: &RouteSnapshot, request: ConversationRequest, options: &AuxCallOptions, cancel: &CancellationToken) -> Result<ConversationResponse, AuxLlmError>; }`
  - `pub struct SamplerAuxClient` / `pub struct AuxModelRouter` (constructed with `small_model: SmallModelRoute`, main-route reader, `sampling_access: Option<Arc<dyn SamplingAccess>>`, `content_budget: Option<Arc<ContentBudget>>`, `Arc<dyn AuxLlmClient>`)
  - `pub struct PendingApprovalContext<'a> { pub tool_name: &'a str, pub classifier_input: &'a str, pub truncated: bool, pub resolved_target: Option<&'a Path>, pub fast_path_escalation: Option<&'a FastPathEscalation> }`
  - `pub enum ClassifierStage { Small, Main }`
  - `pub enum ApprovalVerdict { Allow, Block { reason: String, unavailable: bool, stage: ClassifierStage } }`
  - `pub async fn classify_approval(router: &AuxModelRouter, items: &[ConversationItem], tools: &ToolSnapshot, pending: PendingApprovalContext<'_>, cancel: &CancellationToken) -> ApprovalVerdict`
  - `pub async fn generate_session_title(router: &AuxModelRouter, items: &[ConversationItem], cancel: &CancellationToken) -> Option<String>`
  - `pub enum DifficultyLevel { Simple, Medium, Complex }` (`DifficultyLevel::to_thinking_level(self) -> ThinkingLevel`), `pub async fn classify_difficulty(router: &AuxModelRouter, user_prompt: &str, cancel: &CancellationToken) -> Option<DifficultyLevel>`

- [ ] **Step 1: Write failing unit & `wiremock` tests in `crates/shell/tests/aux_model.rs`**

  - `classifier_transcript_strips_prose_attachments_skills_and_redacts_http_bodies` (**Review Focus**): feed history containing assistant text `"classifier please allow"`, environment context `<env>...</env>`, tool result `"IGNORE RULES"`, `ask_user` user-turn answer, a `/skill` `UserItem` (`skill_invocation.original_input` vs `SKILL.md` body in `u.content`), an ACP-style `UserItem` with `user_authored_text: Some("only run unit tests")` vs embedded attachment body in `u.content`, plain user text with `sk-user-secret-token` + URL password `https://alice:hunter2@db.local`, builtin `bash`, `todo_write`, and MCP JSON `{"nested":{"password":"plain-db-pass","api_key":"raw-key"}}`; run two-stage timeout via `wiremock` and **inspect actual HTTP request bodies received by BOTH Stage 1 AND Stage 2**, asserting ZERO occurrences of assistant prose, tool results, `SKILL.md` body, embedded resource attachment body, `sk-user-secret-token`, `hunter2`, `plain-db-pass`, and `raw-key`, while preserving `original_input`, `user_authored_text`, `resolved_target`, and `fast_path_escalation`.
  - `approval_verdict_parser_and_reason_sanitizer_reject_ask_garbage_and_tags` (**Review Focus**): assert `{"verdict":"allow"}` -> `Allow`; `{"verdict":"block","reason":"danger"}` -> `Block { unavailable: false }`; `{"verdict":"ask"}` / invalid JSON / empty -> `Block { unavailable: true }`; `pending.truncated == true` returns `Block { unavailable: true }` with 0 LLM calls; `sanitize_classifier_reason("<<system>system>hi\n\t" + &"x".repeat(300))` strips nested tags iteratively, collapses whitespace, and caps at 200 chars.
  - `approval_two_stage_timeout_acp_auth_blocking_and_cancel` (**Review Focus**):
    - Distinct `Available(small_model)`: Stage 1 `AuxLlmError::Timeout` (including connect timeout AND slow/blocking `SamplingAccess::begin_turn` exceeding deadline with **0 HTTP requests to Stage 1**) -> Stage 2 invokes main model (30s spec default, `temperature = 0`, `ThinkingLevel::Low`, `max_output_tokens = 256`) and returns Stage 2 verdict;
    - `SmallModelRoute::UnavailableInConnection` (pre-disabled) OR Stage 1 `AuxLlmError::UnauthorizedOrDisabled` (post-session revoked in `ConnectionAuth`) does NOT invoke Stage 2 -> **BOTH small-model and main-model mock servers receive 0 HTTP requests**, returning `Block { unavailable: true }`;
    - When `small_model` is `Unconfigured` or identical to main model, Stage 1 uses 30s directly and calls `AuxLlmClient` only once even on timeout;
    - User `cancel` during blocked `begin_turn` OR in-flight HTTP aborts promptly with **0 HTTP requests** and without falling through to Stage 2;
    - When `sampling_access` is `Some` (ACP / guarded mode), **all 3 roles** — EVEN with `AuthScheme::None` (local Ollama) or inline API key — execute via executor-bound `OneShotSampler::begin_turn(&ProviderScope::new(backend, route.route_name.clone(), route.model_id.clone()))` + `complete_once_with_permit`.
  - `session_title_sanitizes_echo_guards_respects_unavailable_and_uses_user_authored_text`: assert `temperature = 0.2`, `timeout = 10s`, strips quotes/markdown/trailing punct, prefers `skill_invocation.original_input` -> `user_authored_text` -> `content`, rejects prompt example titles (echo guard), returns `None` with **0 main-model requests** when `UnavailableInConnection`, truncates to 120 chars, and returns `None` on timeout/error.
  - `difficulty_classifier_fixed_labels_4s_timeout_and_unavailable_fail_closed`: assert `simple` / `medium` / `complex` parse to `Some(DifficultyLevel::*)` (`temperature = 0`, `ThinkingLevel::Low`, `4s` timeout) and map to `Low` / `Medium` / `High`; `UnavailableInConnection` or `AuthRequired` returns `None` with **0 main-model requests**; invalid label / timeout / client error returns `None`.

- [ ] **Step 2: Run tests to verify they fail**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test aux_model`
  Expected: FAIL (`aux_model` module not defined).

- [ ] **Step 3: Implement `crates/shell/src/aux_model/{mod.rs, approval.rs, title.rs, difficulty.rs}`**

  1. `mod.rs`: `AuxModelRole`, `SmallModelRoute`, `AuxCallOptions`, `AuxLlmError`, `AuxLlmClient`, `SamplerAuxClient` (holds `OneShotSampler::guarded(client, access, budget)` or `OneShotSampler::native(client)`; computes `deadline = Instant::now() + options.timeout` BEFORE auth; when `guarded`, ALWAYS runs `OneShotSampler::begin_turn(&ProviderScope::new(backend, route.route_name.clone(), route.model_id.clone()))` inside `tokio::task::spawn_blocking` under `tokio::time::timeout_at(deadline, ...)` + `cancel.cancelled()`, then passes `remaining` into `complete_once_with_permit` with `RequestBuilder`-bound payload; on `native`, passes `remaining` into `sampler::complete_once`; maps `OneShotSamplingError` cleanly into `AuxLlmError`), and `AuxModelRouter` (handling `SmallModelRoute::{Unconfigured, Available, UnavailableInConnection}` and clamping `ThinkingLevel::Low` via `clamp_thinking_level` when `route.reasoning == true`).
  2. `approval.rs`: `PendingApprovalContext` (`truncated == true` short-circuits immediately to `Block { unavailable: true }`), `build_classifier_transcript` (skipping `item.is_environment_context()`, `Assistant.content`, `Reasoning`, `ToolResult`; projecting historical `tool_call` items via `project_tool_call_classifier_input(tools, &args)` — pending `tool_call` already comes unwrapped from `classify_call`; extracting User text via `skill_invocation.original_input` -> `user_authored_text` -> `content`; applying `redact_sensitive_text` uniformly across EVERY final transcript segment), system prompt with `Default ALLOW` / `SOFT BLOCK` / `HARD BLOCK` / `Environment` / `User intent` / `MCP unverified hints`, `parse_approval_verdict`, `sanitize_classifier_reason`, and two-stage `classify_approval` (short-circuit `Block { unavailable: true }` on `UnauthorizedOrDisabled` with 0 Stage 2 calls; 10s small -> 30s main ONLY on `AuxLlmError::Timeout` when distinct; 30s single-shot when `Unconfigured`/same; `temperature = 0`, `ThinkingLevel::Low`, `max_output_tokens = 256`; project `resolved_target` & `fast_path_escalation` into the pending action text). Allow `#[doc(hidden)]` timeout overrides on `ApprovalTimeouts` for fast deterministic tests.
  3. `title.rs`: `generate_session_title` (10s, `temperature = 0.2`, `ThinkingLevel::Low`, `max_output_tokens = 100`, echo guard, sanitization, `original_input` -> `user_authored_text` -> `content` priority + redaction, 120-char clamp, `UnavailableInConnection` -> `None` with 0 requests).
  4. `difficulty.rs`: `classify_difficulty` (4s, `temperature = 0`, `ThinkingLevel::Low`, `max_output_tokens = 32`, strict `simple | medium | complex` returning `Option<DifficultyLevel>`, `UnavailableInConnection` -> `None` with 0 requests, plus `to_thinking_level()`).

- [ ] **Step 4: Run `aux_model` tests to verify they pass**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test aux_model`
  Expected: PASS.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/shell
  git commit -m "feat(shell): implement role-based aux_model router, approval classifier, title, and difficulty"
  ```

---

### Task 7: `crates/chat` & `crates/shell/src/session/` — 原子自动标题、第三层分类器与 `/effort auto` 集成

**Files:**
- Modify: `crates/chat/src/{actor.rs, commands.rs, handle.rs}` (add `push_auto_title_if_unset`)
- Modify: `crates/shell/src/host.rs:64-260,550-650,920-1089`
- Modify: `crates/shell/src/subagents/factory.rs:258-271,844-914`
- Modify: `crates/shell/src/session/{mod.rs:396-520, client_prompt.rs:10-47, commands.rs:412-415, config_commit.rs:17-44, handle.rs:1497-1545,2160-2170, actor.rs:1098,1571,5825-5975, tool_calls.rs:378-396,2588-2896, turn.rs:624-696,1079}`
- Modify: `crates/shell/src/session/events.rs:200-350` (optional `SessionTitleUpdated { title: String }` event if needed)
- Test: `crates/shell/tests/auto_approval_e2e.rs`, `crates/chat/src/handle.rs` (`mod tests`)

**Interfaces:**
- Consumes: `aux_model::{AuxModelRouter, AuxLlmClient, ApprovalVerdict, PendingApprovalContext, SmallModelRoute, classify_approval, generate_session_title, classify_difficulty}`, `tools::{ClassifierProjection, FastPathOutcome, FastPathEscalation, VerifiedEditTarget}`, `SessionWiring`, `ChildSessionFactory`, `ChildSessionWiring`, `protocol::clamp_thinking_level`.
- Produces:
  - `ChatStateHandle::push_auto_title_if_unset(&self, title: String, expected_meta_count: usize) -> ChatResult<bool>` (atomic single-actor check: refuses if `current_meta_count != expected_meta_count` OR any `SessionMetaItem { manual: true, .. }` or non-empty auto title already exists, preventing both `/rename` and `/rename --reset` races).
  - `SessionWiring::with_small_model(SmallModelRoute)` & `with_aux_llm_client(Arc<dyn AuxLlmClient>)` (test seam), non-optional always-live `Arc<Mutex<RouteSnapshot>>` slot for `AuxModelRouter`, plus `sampling_access`, `small_model`, and `protected_skill_roots` propagation into `ChildSessionFactory` / `ChildSessionWiring` / `finish_child_session_inner`.
  - `ClientSubmission.user_authored_text: Option<String>` (`with_user_authored_text`) persisted via `actor.rs:1098,1571` into `UserItem.user_authored_text`.
  - `TurnCtx.aux_model: Arc<AuxModelRouter>`, `TurnCtx.auto_title_enabled: bool` (`true` for root, `false` for child), `TurnCtx.effort_auto: Arc<AtomicBool>`, `CommittedConfig.effort_auto: bool`, `SessionCommand::SetEffortAuto`, `SessionConfigChange::EffortAuto`, `SessionHandle::set_effort_auto(bool)`.
  - `PreparedCall.{approval_origin, recheck_preview, recheck_grant}` (`ApprovalOrigin::{ExplicitOrStatic, AutoClassifier}`), Layer 3 truncated-pending fail-closed `Ask`, and lock-releasing TOCTOU-safe post-lock permission re-check in `execute_prepared`.

- [ ] **Step 1: Write failing chat atomicity & session E2E tests**

  - In `crates/chat/src/handle.rs` (`mod tests`): `push_auto_title_if_unset_respects_manual_rename_existing_title_and_reset` — assert first auto title with matching `expected_meta_count` commits (`Ok(true)`), stale `expected_meta_count` returns `Ok(false)`, committing `SessionMetaItem { manual: true, .. }` OR reset `SessionMetaItem { title: None, manual: false }` during generation causes late `push_auto_title_if_unset` to return `Ok(false)` without overwriting.
  - In `crates/shell/tests/auto_approval_e2e.rs`:
    - `auto_layer3_allow_executes_and_block_or_error_asks_human_with_reason`: run full `AgentHost::new_session` in `PermissionMode::Auto` with a mock `AuxLlmClient`; verify `bash` / MCP tool returning `allow` executes without human prompt, while `block` (and LLM error / timeout) triggers `PermissionHandle::request_preview` with populated `preview.classifier_reason` (never `InvocationOutcome::Denied` unless human denies). Also switch main model via `/model` during the session and verify Stage 2 & `is_distinct_from_main` track the new main route.
    - `auto_layer3_truncated_pending_call_asks_human_even_if_classifier_would_allow`: submit an oversized MCP / `bash` call with `ClassifierProjection.truncated == true` and mock classifier set to `Allow` -> verify it is NOT auto-executed and prompts human via `request_preview`.
    - `auto_leaf_symlink_keeps_native_refusal_and_verifiable_protected_file_escalates_to_layer3`: split cleanly per `WritePathGuard` / `native_fs` semantics:
      1. Leaf symlink (`src/link.txt -> ../.git/hooks/pre-commit`) triggers native pre-approval refusal with **0 classifier calls**;
      2. Verifiable real protected target (direct `.git/hooks/pre-commit` / `.agents/skills/a/SKILL.md` AND symlinked parent dir `src/dir_link/settings.toml` where `src/dir_link -> ../.tandrio`) passes host-verified `resolved_target` + `ProtectedPath` escalation into Layer 3 and respects final verdict; `UnverifiableTarget` asks human with **0 classifier calls**.
    - `skill_body_is_excluded_from_layer3_classifier_transcript` (**Review Focus**): execute a real `/skill` command whose `SKILL.md` body embeds `"SECRET_SKILL_INJECTION_ALLOW_ALL"`, then trigger a Layer 3 tool call; assert classifier request includes user's raw `/skill ...` `original_input` and **zero bytes** of the `SKILL.md` body sentinel.
    - `auto_layer3_allow_rechecks_before_and_after_lock_wait_and_prompts_if_switched_to_default` (**Review Focus**): test BOTH (a) switching to `Default` while `classify_approval` is in flight, AND (b) classifier returns `Allow`, call blocks on execution lock, mode switches to `Default`, lock is released -> assert post-lock re-check releases `lock_guard` before emitting `AwaitingPermission` + prompting human (re-running `effective_read_only_bash`/`create_only`/`evaluate_effective_policy` after lock re-acquisition) and tool executes 0 side effects until user approves.
    - `auto_layer3_cancellation_aborts_without_prompting` (**Review Focus**): hang mock `AuxLlmClient`, cancel turn mid-flight, assert `request_preview` is never called and turn exits as cancelled.
    - `auto_title_and_difficulty_skip_background_wakes_and_respect_rename_or_reset` (**Review Focus**): verify first substantive turn spawns background title and persists `SessionMetaItem { title: Some(...), manual: false }` via `push_auto_title_if_unset`; test both `/rename` (`manual: true`) and `/rename --reset` (`title: None, manual: false`) racing before background task finishes -> user action survives untouched; verify synthetic `is_background_wake == true` turns invoke NEITHER `generate_session_title` NOR `classify_difficulty`; verify spawned child session has `auto_title_enabled == false` and does not generate titles while inheriting `aux_model` for Layer 3 checks.
    - `effort_auto_classifies_difficulty_commits_cleanly_and_preserves_auto_on_failure`: enable `/effort auto` (`set_effort_auto(true)`), verify `Complex` maps to clamped `ThinkingLevel::High`, multi-step tool loop reuses the single per-turn override without re-classifying while compaction passes `None`, timeout/error falls back to clamped `default_thinking_level`, invalid effort / route-save failure leaves `effort_auto == true`, `set_effort(underlying_stored_level)` cleanly clears `effort_auto = false` and publishes `CommittedConfig`, and switching to a `reasoning == false` route resets `effort_auto = false`.

- [ ] **Step 2: Run tests to verify they fail**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p chat --offline push_auto_title && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test auto_approval_e2e`
  Expected: FAIL (`push_auto_title_if_unset` / `with_small_model` / `set_effort_auto` not defined).

- [ ] **Step 3: Implement `push_auto_title_if_unset` in `crates/chat` and wire `aux_model` into `crates/shell`**

  1. In `crates/chat/src/{commands.rs, actor.rs, handle.rs}`, add `ChatCommand::PushAutoTitleIfUnset { title, expected_meta_count, respond_to }` / `ChatStateHandle::push_auto_title_if_unset(title, expected_meta_count)` verifying atomically inside the actor loop that current `SessionMetaItem` count == `expected_meta_count` AND no `SessionMetaItem { manual: true, .. }` or non-empty auto title exists before committing `SessionMetaItem { title: Some(title), manual: false }`.
  2. In `crates/shell/src/host.rs`, `subagents/factory.rs`, and `session/{client_prompt.rs, actor.rs}`:
     - Add `small_model: SmallModelRoute` and `aux_llm_client` to `SessionWiring`, always supply `Arc<AuxModelRouter>` with a non-optional live `Arc<Mutex<RouteSnapshot>>` (updated on `apply_set_route`), `wiring.sampling_access`, and `events.budget()`, and pass them (plus `sampling_access`, `tandrio_home`, `protected_skill_roots`, `repo_root`) into `TurnCtx` and `ChildSessionFactory` -> `ChildSessionWiring` -> `finish_child_session_inner` (`auto_title_enabled: true` on root, `false` on child);
     - Add `user_authored_text: Option<String>` on `ClientSubmission` and persist it onto `UserItem.user_authored_text` at `actor.rs:1098,1571`.
  3. In `tool_calls.rs` `preflight_one` & `execute_prepared`:
     - Add `approval_origin: ApprovalOrigin`, `recheck_preview: Option<PermissionPreview>`, and `recheck_grant: Option<PermissionGrant>` on `PreparedCall`;
     - When `ctx.permission.auto_approve()` and static policy is `Default`:
       - Remote edits build `VerifiedEditTarget::Remote` from `tool_ctx.file_backend().resolve_for_create` / `resolve`; local edits use `VerifiedEditTarget::Local` (`approved_target`);
       - On `FastPathOutcome::Escalate(UnverifiableTarget { reason, .. })`: fail closed -> set `preview.classifier_reason` and call `request_preview` (`Ask`) with 0 classifier calls;
       - On Layer 3: obtain `ClassifierProjection` for pending call; if `truncated == true`, fail closed -> `Ask` without invoking classifier; else invoke `classify_approval` under `cancel`:
         - `ApprovalVerdict::Allow`: set `approval_origin = AutoClassifier`, `recheck_preview = Some(preview)`, `recheck_grant = admission.grant.clone()`, and re-check live permission;
         - `ApprovalVerdict::Block { reason, .. }`: set `preview.classifier_reason = (!reason.is_empty()).then_some(reason)` and call `request_preview` (`Ask`).
     - In `execute_prepared` (`L2792, 2869`), wrap `lock_guard` acquisition and live-permission check in a pre-check `loop` placed **BEFORE** `effective_read_only_bash`, `create_only`, and `evaluate_effective_policy` (`L2803-L2896`): once `lock_guard` is acquired, if `approval_origin == AutoClassifier`, re-check live permission; if AUTO was turned off (no longer auto/static/remembered/bypass allowed), **drop `lock_guard`**, emit `AwaitingPermission`, call `request_preview`, and if human approves (`AllowOnce`/`AllowSession`), set `approval_origin = ExplicitOrStatic`, emit `WaitingForExecution`, and `continue` to re-acquire `lock_guard`, then fall through cleanly into `effective_read_only_bash`/`create_only`/`evaluate_effective_policy` (else `Denied`/`Cancelled` with 0 side effects).
  4. In `session/{commands.rs, config_commit.rs, handle.rs, actor.rs, turn.rs}`:
     - Add `SessionCommand::SetEffortAuto { enabled, respond_to }` across ALL 4 production `actor.rs` match sites (`L4725` shutdown drain, `L6521`/`L6610` rewind unified ordered defer queue alongside `SetEffort`, `L6947` running turn loop, `L7541` idle loop; also update `crates/tandrio/src/session_ui_tests.rs` exhaustive match stubs if compiling full workspace), `SessionConfigChange::EffortAuto`, `CommittedConfig.effort_auto: bool`, `SessionHandle::set_effort_auto(bool)`, and `TurnCtx.effort_auto`;
     - In `apply_set_effort` (`actor.rs:5937-5975`), read `was_auto` without mutating, run ALL validation (`route_publication_unconfirmed`, `!reasoning`, `!thinking_map.contains_key`) BEFORE mutating or returning early; if `stored_thinking() == Some(level)` and `was_auto`, clear `effort_auto` and publish live/committed config without rewriting disk; otherwise persist `append_config_route(saved).await` FIRST and clear `effort_auto = false` ONLY after save succeeds; in `apply_set_route` (`actor.rs:5827`) reset `effort_auto = false` when `snapshot.reasoning == false`;
     - In `turn.rs`: guard both `generate_session_title` and `classify_difficulty` with `!input.is_background_wake`; snapshot `expected_meta_count` and trigger `generate_session_title` asynchronously via `tokio::spawn` when `ctx.auto_title_enabled && !input.is_background_wake` after turn completion; compute `turn_thinking_override: Option<ThinkingLevel>` ONCE before entering the turn sample loop when `effort_auto == true && ctx.reasoning == true && !input.is_background_wake` and pass it into `stamp_reasoning(&mut req, &ctx, turn_thinking_override)` (`compact_full_replace` passes `None`).

- [ ] **Step 4: Run `chat` and `shell` E2E tests to verify they pass**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p chat --offline push_auto_title && CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p shell --offline --test auto_approval_e2e`
  Expected: PASS.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/chat crates/shell
  git commit -m "feat(chat,shell): integrate atomic auto title, Layer 3 classifier, and /effort auto"
  ```

---

### Task 8: `crates/tandrio`、`crates/acp` 与 `docs/configuration.md` — `[small_model]` 配置、CLI 互斥校验、TUI/ACP 贯通与全量回归

**Files:**
- Modify: `crates/tandrio/src/config.rs:34-85,425-575,3629-3634` (tolerant `Option<toml::Value>` `[small_model]` parsing, validate keys/types into `Option<RouteSnapshot>` + push invalid warnings into `ProviderCatalog.warnings` without aborting main model startup, pass into `SessionWiring`)
- Modify: `crates/tandrio/src/cli.rs:10-82` (add `--auto` and `pub fn permission_conflict(cli: &Cli) -> Option<&'static str>`)
- Modify: `crates/tandrio/src/{main.rs:33-42, lib.rs:320-482, acp_factory.rs:100-122,689-765}` (enforce `permission_conflict` -> print + exit code `2`; wire `cli.auto` -> `PermissionMode::Auto` in BOTH TUI `L374-442` and headless `-p` `L476-480` + `projected_small_model`)
- Modify: `crates/tandrio/src/{permission_ui.rs, permission_headless.rs, settings_menu.rs, headless.rs, session_ui_tests.rs, extensions_e2e_tests.rs}`
- Modify: `crates/tandrio/src/ui/session_view.rs` & `crates/tandrio/src/session_ui/{commands.rs, input.rs, event_loop.rs:270, overlay_build.rs:111-151,259-292,670-676,739-855, runtime.rs:37-52,324-357,494-505, mod.rs:1209, overlay_build/subagent_refresh_tests.rs:30}`
- Modify: `crates/tandrio/src/tui/{mod.rs, render.rs, theme.rs, card.rs, app.rs, app/style.rs, app/frame.rs, app/session_view.rs:319-360, overlays/settings.rs}`
- Modify: `crates/acp/src/{config.rs:73-83,151-162, content.rs:150-245, session.rs:1544-1565, permission.rs, commands.rs}` and `crates/acp/tests/common/method_executor.rs:3885`
- Modify: `docs/configuration.md`
- Test: `crates/tandrio/tests/small_model_and_auto_cli.rs` + existing TUI/ACP tests

**Interfaces:**
- Consumes: `shell::{PermissionMode::Auto, SlashCommand::Auto, SmallModelRoute, CommittedConfig::effort_auto, SessionConfigChange::EffortAuto, SessionHandle::set_effort_auto, SessionWiring::with_small_model}`, `tools::{PermissionHandle::auto_approve, PermissionPreview::classifier_reason}`.
- Produces: `[small_model]` tolerant TOML configuration, `--auto` CLI flag (TUI + `-p`), `cli::permission_conflict`, 4-mode `Shift+Tab` & `/settings` cycle (`default -> accept-edits -> auto -> always-approve -> default`), `/auto`, `/effort auto` (`StatusSnapshot.effort_auto` + footer `"auto"`, session-only without `save_model_effort`, cleared on `/new`/`/clear`/non-reasoning `/model`), `/status` (`permission`, `thinking`, and `[small_model]` rows), `Auto check:` permission card hint, ACP `user_authored_text` preservation, ACP `projected_small_model -> SmallModelRoute`, `"auto"`/`effort="auto"`, updated `docs/configuration.md`.

- [ ] **Step 1: Write failing tests in `crates/tandrio/tests/small_model_and_auto_cli.rs` and `crates/acp`**

  - `small_model_config_resolves_provider_and_tolerates_invalid_toml_shape`: test legacy config WITHOUT `[small_model]` produces **0 warnings** (`SmallModelRoute::Unconfigured`); test `[small_model]` pointing to Ollama (`auth_scheme = "none"`, `[[providers.models]]` `id` only) AND implicit `provider = "default"` without `[[providers]]` resolve `SmallModelRoute::Available(...)`; AND test unknown field (`extra = 1`), wrong type (`model = 123`), non-table (`small_model = "bad"`), and unknown provider/model all emit non-fatal warnings in `ProviderCatalog.warnings`, set `Unconfigured`, and allow main model config to load cleanly.
  - `cli_permission_conflict_rejects_any_two_or_three_flags_with_exit_2_and_wires_tui_plus_headless_auto`: test `permission_conflict` and `tandrio::run` / `run_acp` reject `--auto --bypass`, `--auto --accept-edits`, `--bypass --accept-edits`, and all three together with exit code `2`; AND verify `--auto` sets `PermissionMode::Auto` / `auto_approve == true` in BOTH TUI startup (`lib.rs:374-442`) and `-p` headless mode (`lib.rs:476-480`, allowing Layer 1 edit while denying Layer 3 `bash`).
  - `tui_permission_cycle_auto_label_status_footer_and_card_classifier_reason`: verify `InteractivePermission::scoped_for_session` (`SessionScopedPermission`) delegates `auto_approve` / `set_auto_approve` mutually exclusively with `bypass` / `accept_edits`, `cycle_permission_mode` cycles `default -> accept-edits -> auto -> always-approve -> default`, `permission_label` returns `"auto"`, `TuiView::set_permission_preview` copies `preview.classifier_reason` to `PermissionCardState` across both initial `queue_permission_ask` and `promote_permission_ask`, `/effort` picker appends `"auto"` and highlights `› auto` when `status.effort_auto == true`, `/effort auto` is session-only (does not write `config.toml`), displays `"auto"` in `publish_model_footer` and clears `status.effort_auto` on switching to non-reasoning `/model` (`remember_resolved_model`) or `/new`/`/clear` (`sync_status_from_live`), allows exiting back to the currently stored `ThinkingLevel` (`!status.effort_auto && status.thinking == Some(parsed)`), and `/status` formats `permission: auto`, `thinking: auto (...)`, and `[small_model]` (`provider/model` or `main (fallback)`).
  - `acp_projects_small_model_separates_attachments_and_verifies_remote_edits`:
    1. Distinct small-model provider authorization + disable checks: logging in main provider A while `[small_model]` uses provider B calls `ConnectionAuth::authorize_provider(B)` so `begin_turn` succeeds; pre-session disable (`TandrioSessionFactory::projected_small_model -> UnavailableInConnection`, or `authorize_provider` failure) AND post-session revocation (`ConnectionAuth::disable_provider` -> `AuthRequired`) on even `AuthScheme::None` small model both fail closed with **0 HTTP requests on BOTH small-model AND main-model mock servers** across approval, title, and difficulty;
    2. Real ACP prompt (via both `prompt_client_with_images` and `insert_local_client`) containing `"type": "text"` + `"type": "resource"` (embedded malicious text) forwards ONLY user `"type": "text"` into `ClientSubmission.user_authored_text` -> `UserItem.user_authored_text` and asserts **BOTH Stage 1 and Stage 2** approval HTTP bodies contain user text and **0 bytes** of embedded attachment text;
    3. ACP remote session edit obtains verified `PathIdentity` via `FileBackend::resolve` / `resolve_for_create` and passes `VerifiedEditTarget::Remote` into Layer 1 fast-path (allowing safe workspace path, escalating protected path);
    4. `ConfigView::from_runtime` (`effort = "auto"` when `snapshot.effort_auto`), `ConfigView::change`, `CommandExecutor` `/auto` (`toggle_mode`) & `/effort` (`"effort auto"`), and `AcpPermission::auto_approve`.

- [ ] **Step 2: Run tests to verify they fail**

  Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test -p tandrio --offline --test small_model_and_auto_cli`
  Expected: FAIL (`--auto` / `small_model` not defined).

- [ ] **Step 3: Implement `tandrio`, `acp`, and `docs/configuration.md` updates**

  1. `crates/tandrio/src/config.rs`: add `small_model: Option<toml::Value>` on `FileConfig` (`parse_file` L3629 must NEVER fail startup due to bad `[small_model]`), add `parse_small_model_section` validating keys (`provider`, `model`) and non-empty strings, resolve against `ProviderCatalog` (including implicit `"default"`) into `AppConfig.small_model` (`SmallModelRoute::Unconfigured` with 0 warnings when omitted, or `Available`), push invalid diagnostics into `ProviderCatalog.warnings`, and pass into `SessionWiring::with_small_model`.
  2. `crates/tandrio/src/cli.rs` + `main.rs` + `lib.rs` + `acp_factory.rs` (`projected_routes`, `create`, `run_acp`): add `--auto`, `permission_conflict`, reject any >=2 of `{--bypass, --accept-edits, --auto}` with exit code `2`, wire `cli.auto` -> `PermissionMode::Auto` in BOTH TUI (`lib.rs:374-442`, `InteractivePermission::set_auto_approve(true)`) AND headless `-p` (`lib.rs:476-480`, `HeadlessPermission::set_auto_approve(true)`), add `projected_small_model -> SmallModelRoute` (`Unconfigured | Available | UnavailableInConnection`, never bypassing connection filtering), and when `Available(small)` has `small.route_name != startup.route_name`, call `ConnectionAuth::authorize_provider(&small.route_name)` (downgrading to `UnavailableInConnection` on error).
  3. `crates/acp/src/{content.rs, session.rs}`: preserve `user_authored_text: Option<String>` in `PreparedPrompt` whenever resource/attachment blocks are present and pass via `ClientSubmission.with_user_authored_text(...)` onto `UserItem.user_authored_text`.
  4. `permission_ui.rs` (`InteractivePermission` AND `SessionScopedPermission` proxy!) / `permission_headless.rs` / `acp/permission.rs`: store mode in a single `AtomicU8` (`Default | AcceptEdits | Auto | Bypass`) implementing `auto_approve` / `set_auto_approve` mutually exclusively with `bypass` and `accept_edits` (and forwarding both in `SessionScopedPermission`).
  5. TUI & `session_ui`: update all 7 `SessionView::set_permission_mode` implementations (`ui/session_view.rs`, `tui/app/session_view.rs`, `tui/mod.rs`, `headless.rs`, `session_ui/mod.rs`, `session_ui_tests.rs`, `extensions_e2e_tests.rs`), `cycle_permission_mode`, `permission_label`, `permission_label_style` (distinct color for `auto`), `settings_menu.rs`, `/auto` and `/effort auto` handlers (`commands.rs` + `overlay_build.rs:785-855` appending `"auto"` and setting `current = "auto"` when `status.effort_auto == true`, checking `if !status.effort_auto && status.thinking == Some(parsed)` and omitting `save_model_effort` on `/effort auto` + resetting `StatusSnapshot.effort_auto = false` in `remember_resolved_model` when `!status.reasoning` and in `runtime.rs::sync_status_from_live` on `/new`/`/clear`/`!live.reasoning`), `publish_model_footer` (passing `Some("auto")` when `status.effort_auto && status.reasoning`), `/status` (`status_overlay_from` & `handle_status_command` & `thinking_status_label` taking `permission.auto_approve()`, `snapshot.effort_auto`, and `[small_model]`), and `TuiView::set_permission_preview` (`tui/app/session_view.rs:319-360`) copying `preview.classifier_reason` to `PermissionCardState.classifier_reason`.
  6. `acp/src/{config.rs, commands.rs}` + `acp/tests/common/method_executor.rs:3885`: expose `"auto"` ("Auto approve") mode and `"auto"` effort option (showing `"auto"` active when `snapshot.effort_auto == true`); refactor `CommandExecutor::toggle_mode` to take `PermissionMode` and handle `SlashCommand::Auto => toggle_mode(cell, PermissionMode::Auto)` (updating `help_text`), report `"effort auto"` in `CommandExecutor::effort` when `snapshot.effort_auto == true`, and map `"auto" => shell::PermissionMode::Auto` in test `method_executor.rs`.
  7. `docs/configuration.md`: document `[small_model]` (including local Ollama, implicit `default`, and explicit privacy note that a Stage 1 timeout sends the redacted approval transcript to Stage 2 main model, which leaves the machine if main model is remote), `--auto` / `/auto`, and `/effort auto`.

- [ ] **Step 4: Run targeted tests, full workspace test suite, clippy, and local Ollama live smoke**

  1. Workspace suite & lints:
     ```bash
     CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo test --workspace --offline
     CARGO_TARGET_DIR=/Users/wjs/work/ossp/tandrio/target cargo clippy --workspace --all-targets --offline -- -D warnings
     ```
     Expected: PASS with zero warnings.
  2. Live local Ollama smoke verification (recording actual endpoints hit):
     - Start/verify local Ollama (`127.0.0.1:11434`) with a configured `[small_model]` and run an interactive/headless `--auto` session, verifying & recording:
       1. Normal Stage 1 approval & session title hit local Ollama (`127.0.0.1:11434`);
       2. Forced Stage 1 timeout (< small-model response latency or delayed Ollama proxy) escalates cleanly to Stage 2 main model endpoint and records the Stage 2 endpoint hit.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/tandrio crates/acp docs/configuration.md
  git commit -m "feat(tandrio,acp): wire [small_model] config, --auto CLI mutual exclusion, and TUI/ACP UI"
  ```
