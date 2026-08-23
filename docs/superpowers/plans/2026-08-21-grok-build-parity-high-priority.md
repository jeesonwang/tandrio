# Grok Build 高优先级对齐项（NB-PARITY-001/002/003/004）Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 为 nanobuild 实现四个高优先级对齐项：provider reasoning/opaque state 无损往返、权威 usage 校准本地估算、hard-deny 权限规则引擎 + workspace 写边界、prompt 文件快照与 `/rewind`。

**Architecture:** 扩展 `ConversationItem` 类型契约（新增 Reasoning/BackendToolCall 平级 item、`ProviderScope` 与 UserItem.images），provider opaque state 以不可变、保留原始 JSON 词法字节的 `ProviderRawItem` 持久化，仅允许同 provider scope 的 encoder 解析临时副本做 wire 清洗；sampler 三个 accumulator 捕获 provider state 并以 `items: Vec<ConversationItem>` 形式返回。chat actor 持有 TokenLedger（仅 Complete usage 建立权威基线，meta sidecar 通过 JSONL anchor 校验/恢复增量）。nanobuild-tools 新增 fail-closed 的 `PermissionPolicy`（gitignore 语义 globset，不是 `glob` crate）；**read/list/grep/write/replace/delete 的 `run()` 必须调用 guard**，不能只在 `rules.rs` 里定义。write/delete 工具受 workspace 边界约束。本计划与 Pi 一样没有 OS sandbox，**默认允许 bash**（沿用现有确认 / `--bypass`）；工具层路径 deny 不能声称约束了 shell。用户可显式设置 `bash_requires_sandbox = true` 才会在无 sandbox 时拒绝全部 bash。生产 `SessionWiring` 由 `nanobuild` 装配后传入 `AgentHost::new_session_with_max_turns`（含 `/clear`）；host **禁止**在内部 `SessionWiring::new` 丢掉 caller 的 policy。`session_policy_from_app_config` 是 `nanobuild` 的自由函数，不是 `SessionPolicy` 的 inherent 方法。chat/shell 使用稳定 prompt index、每 prompt checkpoint（即使无文件变化）、taint 标记和事务日志实现可恢复 `/rewind`。本阶段新增受 policy、snapshot 与 transaction 保护的 `delete_file`，不交付 `/fork`、OS sandbox 或 rename 工具。

**Tech Stack:** Rust（Cargo workspace），serde/tokio/async-trait/globset，无新框架。

**Spec:** `docs/reviews/2026-08-21-grok-build-general-agent-parity-audit.md`（NB-PARITY-001/002/003/004 章节及 §8 验证矩阵）。参考实现：`/Users/wjs/work/ossp/grok-build`。

## Global Constraints

- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 必须在最终状态全部通过；`git diff --check` 无空白错误。
- 硬 **Deny** 在 `--bypass` 下仍然生效（审计 NB-PARITY-003）。**Ask 不压过 bypass**：`--bypass` 跳过 Ask 提示（与现 README 一致，headless `-p --bypass` 不得卡住）。不可拆分的 bash 仅当存在 `tool=bash|any` 的 **Deny** 规则时 fail closed 为 Deny（含 bypass）；只有 Ask 规则时 bypass 仍放行。
- provider usage 缺失/部分/全 0 时绝不中断会话，降级为纯本地估算（NB-PARITY-002）。
- 旧 JSONL（无 schema header、`"content":"string"` 形态）必须可读（NB-PARITY-004）。
- rewind 检测到外部修改时拒绝写入并展示冲突，不静默覆盖（NB-PARITY-004）。
- Chat Completions 不支持 opaque state 时安全忽略，不得串入 assistant text（NB-PARITY-001）。
- `ApiBackend` 只表示 wire shape，不足以隔离 opaque state；opaque state 必须绑定不含凭据的 `ProviderScope`，同 backend 不同 provider/model 也不得互相回放。
- provider raw item 在 sampler/JSONL 中不可变且必须保存 provider item 的原始 UTF-8 JSON 片段；对象键顺序、数字词法与内部空白经 JSONL/load 后保持 byte-stable。`status` 等 output-only 字段只能由匹配 encoder 解析临时副本后移除。
- provider raw state 不允许静默截断：单 item 序列化上限 1 MiB、单 response raw state 总量上限 8 MiB；超限返回明确 sampling/persistence error，整轮不持久化部分 provider state。日志只记录 scope、item type/id 和 byte size，绝不打印 raw/encrypted 内容。
- 规则引擎不是 OS sandbox；bash 无法静态完全约束。默认与 Pi 一样：**打开 bash**，工具层 hard deny / workspace 边界只约束 read/edit/write 工具，不自动禁用 bash。README 必须写明 bash 可以读 `.env`、写出 workspace；不得声称静态 shell 解析提供了文件边界。
- 用户显式 `bash_requires_sandbox = true` 且没有可用 sandbox 时，任意 bash 才 fail closed 为 Deny（含 `--bypass`）。显式 `tool = "bash"` / `any` 的 Deny 规则在 `--bypass` 下仍然生效。
- **生产默认（配置测试锁死）：** 空用户配置启用默认敏感 read/edit deny，且 `enforce_boundary = true`（作用于 write_file/search_replace，以及 Task 7 交付后的 delete_file），`bash_enforcement = Unrestricted`。`echo hi` / `git status` / `cargo test` 走现有确认或 `--bypass`，不被 `bash_verdict` 拒绝。`WorkspaceFileConfig` **手写 `Default`**（`enforce_boundary: true`），禁止 `#[derive(Default)]` 把 bool 默认成 false。装配函数是 `nanobuild::session_policy_from_app_config(&AppConfig, &cwd) -> Result<SessionPolicy, ConfigError>`（因 orphan rule 不能给 tools 的 `SessionPolicy` 写 inherent impl）。`SessionPolicy::default()` 仍是测试无规则行为。锁测试必须经 `AgentHost::new_session_with_max_turns`（及 `/clear` 重建）断言，不能只测装配函数。
- 路径 glob 必须使用 gitignore 语义（workspace 增加 `globset = "0.4"`，不要加 `glob = "1"`）。匹配 forms 对齐 Grok `path_match_forms`：**规范化绝对路径、cwd 相对、`./` 相对**；**不要**匹配「仅文件名」，否则无 `/` 的 pattern（`id_rsa`、`*`）会命中任意目录同名文件。`**/.env` 必须匹配 cwd `.env`、`./.env`、`src/.env` 与更深路径。若 globset 对 `**/.env`×相对 `.env` 不匹配，compile 时额外加入去掉 `**/` 前缀的 matcher，并有测试锁死。
- read/list/grep 的 deny 必须作用于每个实际读取或展示的路径，落点是 `implementations/{read_file,grep,list_dir}.rs` 的 `run()` / `search_file` / `push_entry`，不是只改 `rules.rs`。省略 grep path 不能绕过敏感文件规则。Ask 规则在 preview/同步枚举中不得读内容（跳过该条目）；用户批准或 bypass 后，执行 guard 只批准本次 tool call 中预检实际命中的 Ask rule：带 pattern 的 path rule 绑定 canonical exact path，缺 pattern 的 call-wide Ask 绑定 rule index + 当前 call。Deny 永远不能被 approval token 放行，枚举中新命中的未批准 child-specific Ask 仍跳过。hard deny / workspace boundary 必须在 `preview_summary` 之前判定；Deny 的路径不得被 preview 或 `search_replace::run` 读取。write/delete 的 use-time guard 必须在 `create_dir_all` **之前**以及安全 open/rename/unlink 之前重验 canonical + deny + boundary，并使用 anchored/no-follow 文件操作消除 check/use 竞态。
- 空 Chat Completions（无 reasoning、无 text、无 tools）仍返回 `TurnOutcome::Empty` 且不持久化空 Assistant。仅有 Reasoning/BackendToolCall 才是 `Completed`。
- 快照范围仅限 `read_file` 全文读取与 edit mutation（write_file/search_replace/delete_file）。grep/list_dir 不建内容快照，避免一次仓库 grep 把 checkpoint 标 taint。非 UTF-8 与 >1 MiB 文件记录诊断并标记 checkpoint taint；不能只 `tracing::warn` 后继续生成可 rewind 的 checkpoint。
- 单 prompt 快照增加文件数/总字节上限（建议 256 个、16 MiB）；超过上限标记 taint 并拒绝该范围的文件 rewind，不能静默丢快照。
- 被跳过、无法读取、bash/后台任务可能改写的文件状态必须把 checkpoint 标记为 tainted；tainted checkpoint 不允许执行文件 rewind。
- 每个 prompt 都必须持久化 checkpoint 和稳定 index；compact 不能通过“当前 User 序号”重新解释全局 index。
- rewind sidecar 不得使用会被 `scan_session_entries` 当成会话的 `.jsonl` 扩展名；现码只看 `path.extension() == "jsonl"`（`session_id.rs:69-71`）。
- file、conversation、usage 与 rewind-point 的恢复通过事务日志提交；失败或崩溃后必须可回滚/恢复，不能留下部分 rewind。
- JSONL header 与 `SessionMeta.schema_version` 共用单一 `persist::SCHEMA_VERSION: u32 = 2`。损坏 JSONL / 超限行的 tracing 只记 line number、byte size、error kind，不得把 raw line 打进日志。
- 仅有 Reasoning/BackendToolCall、没有可见 assistant text 的响应视为 Completed 并持久化 items，不得 `push_item` 后再返回 `TurnOutcome::Empty`。`items` 为空才是 Empty；禁止为了「总有一个 Assistant」而 push `Assistant("")`。
- 本计划不交付 `/fork`、OS sandbox 或 rename 工具。rewind 验收覆盖 `write_file` 新建、write/search_replace 修改与 `delete_file` 删除；agent 经 bash 删除的文件仍因 taint 拒绝文件 rewind。
- 提交信息遵循现有风格：`feat:` / `fix:` / `test:` 前缀（见 `git log`）。
- 每次提交前先检查 `git status --short` 与 staged diff，只 stage 当前 Task 的明确文件；命令中的目录级 path 仅在确认目录内没有用户既有/无关更改时使用，绝不能顺带提交未跟踪报告或其他工作树内容。提交前对 **index** 运行 `cargo check --workspace`（或 `git stash --keep-index` 后 check）：工作树全绿但漏 stage 的文件会导致该 commit 无法构建。
- `SessionWiring` 必须 `pub use` 自 `nanobuild-shell`（现码 `lib.rs` 只导出 `AgentHost`）。后续 Task 只给该结构加字段并扩展 `new()` 默认值，保留 `with_policy` / `with_rewind`；禁止用整段 `impl` 覆盖掉已有方法。

---

## File Structure

| 文件 | 责任 | 动作 |
| --- | --- | --- |
| `crates/nanobuild-types/src/types.rs` | `ApiBackend` 增加 `Hash`（`ProviderScope` 需要） | 修改 |
| `crates/nanobuild-types/src/conversation.rs` | 类型契约：ProviderScope/ProviderRawItem/ReasoningItem raw/BackendToolCallItem/UserItem.prompt_index+images/TokenUsage 完整性/ConversationResponse.items。本阶段不引入未使用的 `ContentPart` | 修改 |
| `crates/nanobuild-types/src/conversation/{messages,responses,chat_completions}.rs` | 三个 encoder 对新 item 的渲染 | 修改 |
| `crates/nanobuild-sampler/src/stream/{mod,messages,responses,chat_completions}.rs` | 三个 accumulator 捕获 opaque state、产出 items | 修改 |
| `crates/nanobuild-sampler/src/config.rs`、`Cargo.toml` | 运行时 ProviderScope 的单一来源、非敏感 provider_id derivation，并校验 backend/model 一致性；增加 `sha2.workspace = true` | 修改 |
| `crates/nanobuild-sampler/src/budget.rs` | 估算计入新 item | 修改 |
| `crates/nanobuild-chat/src/{handle,actor,commands,persist,session_id}.rs` | push_item、schema header、ledger 命令、meta sidecar、会话扫描排除 sidecar | 修改 |
| `crates/nanobuild-chat/Cargo.toml` | 增加 `serde.workspace = true`（Task 4 起 TokenLedger/RewindPoint/SessionMeta 需要） | 修改 |
| `crates/nanobuild-chat/src/usage.rs` | TokenLedger + JSONL anchor 校验/恢复 + estimate_items_tokens | 新建 |
| `crates/nanobuild-chat/src/rewind.rs` | FileSnapshot/RewindPoint/taint/transaction journal/plan_rewind/持久化 | 新建 |
| `crates/nanobuild-chat/src/compact.rs` | `split_for_compact` 跨过新 item；切点仍落在 User | 修改 |
| `crates/nanobuild-shell/src/session/{turn,compact}.rs` | 持久化 response.items、record_usage、effective estimate、compact 用 `text()`/`provider_scope`、compact 走 `reseed_after_compaction` | 修改 |
| `crates/nanobuild-shell/src/session/{mod,commands,actor,handle,tool_calls}.rs` | `SessionWiring`、Rewind 命令（oneshot 不阻塞 UI）、policy 预检先于 preview | 修改 |
| `crates/nanobuild-shell/src/session/rewind_state.rs` | prompt 级快照生命周期 | 新建 |
| `crates/nanobuild-shell/src/host.rs`、`lib.rs` | `SessionWiring`（pub use）；`new_session*` 接收 caller wiring，覆盖 scope，不丢 policy/rewind | 修改 |
| `crates/nanobuild-tools/src/rules.rs` | fail-closed 规则引擎、SessionPolicy、ReadPathGuard/WritePathGuard、write boundary、bash enforceability gate | 新建 |
| `crates/nanobuild-tools/src/{bridge,paths,permission,preview,lib,tool.rs}` | 注册 delete_file、normalize_path 提为 pub、preview/execute 分阶段 read guard、ToolContext 注入 guards、re-export | 修改 |
| `crates/nanobuild-tools/src/implementations/{read_file,grep,list_dir,write_file,search_replace,delete_file}.rs` | `run()` 在 anchored open/create/write/unlink 前调用 guard；delete_file 新建 | 修改/新建 |
| `crates/nanobuild-tools/Cargo.toml` | `globset.workspace = true` | 修改 |
| `crates/nanobuild-agent/src/config.rs`、`crates/nanobuild-agent/tests/prompt.rs` | builtin tool 列表加入 `delete_file`，同步工具名/描述测试 | 修改 |
| `crates/nanobuild/src/{config,lib,input,session_ui}.rs` | `session_policy_from_app_config`、生产 wiring 传入 host 与 `/clear`、`/rewind` oneshot（`session_busy` 含 rewind_rx） | 修改 |
| `crates/nanobuild/tests/{headless,session_ui,cli_config}.rs` | `ConversationResponse {` / `SessionWiring` 字面量；空配置经 host 锁 bash + write boundary | 修改 |
| 根 `Cargo.toml` | workspace deps 增加 `globset = "0.4"`（不要加 `glob`）；`serde_json` 启用 `raw_value` 用于从 Responses SSE 捕获原始 item 片段 | 修改 |
| `README.md` / `README.zh-CN.md` | 默认 bash 可用、工具层路径 deny 不约束 shell、可选 `bash_requires_sandbox`、permission/usage/schema/rewind（不含 fork） | 修改 |

---

### Task 1: 类型契约 — ProviderScope/Reasoning raw/BackendToolCall/images/TokenUsage/Response.items + 三个 encoder

**Files:**
- Modify: `crates/nanobuild-types/src/types.rs`（`ApiBackend` 增加 `Hash`，否则 `ProviderScope` 无法派生 `Hash`）
- Modify: `crates/nanobuild-types/src/conversation.rs`
- Modify: `crates/nanobuild-types/src/conversation/messages.rs`
- Modify: `crates/nanobuild-types/src/conversation/responses.rs`
- Modify: `crates/nanobuild-types/src/conversation/chat_completions.rs`
- Modify: `crates/nanobuild-sampler/src/budget.rs`
- Modify: `crates/nanobuild-sampler/src/config.rs`、`Cargo.toml`（增加运行时 `provider_scope`；复用 `reqwest::Url` 与 workspace `sha2` 生成 fallback；保留既有 backend/model 字段时必须校验一致）
- Modify: 根 `Cargo.toml`（workspace `serde_json` 启用 `raw_value`，供 Responses SSE mirror 捕获嵌套 raw item）
- Modify: `crates/nanobuild-shell/src/{lib,host,session/mod}.rs`（`pub use SessionWiring`；替换 `model: String`；与 Task 3 一起提交）
- Modify: `crates/nanobuild/src/{config,lib,session_ui}.rs`（`provider_id` 与 ProviderScope 装配；`new_session_with_max_turns` 补 wiring 实参；与 Task 3 一起提交）
- Test: `crates/nanobuild-types/tests/{messages,responses,chat_completions}.rs`（追加用例）

**Interfaces:**
- Produces（后续任务依赖）：
  - `ConversationItem::Reasoning(ReasoningItem)`、`ConversationItem::BackendToolCall(BackendToolCallItem)`
  - `ProviderScope { backend: ApiBackend, provider_id: String, model: String }`；`provider_id` 来自显式非敏感配置，缺省时对 backend + 规范化 base URL（去掉 query/userinfo）做 SHA-256 并取稳定前缀，不保存/打印原 URL，绝不包含 token/header
  - `ProviderRawItem { json: String }`：构造时用 `serde_json::value::RawValue` 验证它恰好是一个 JSON object，但保存并序列化的是未经规范化的原始 UTF-8 片段；提供 `as_json_str()`、`byte_len()` 与只供 encoder 使用的 `parse_wire_copy() -> serde_json::Value`。JSONL 将 `json` 作为字符串字段持久化，load 后必须逐字节相等，不能先转 `Value` 再 `to_string`
  - `ReasoningItem { scope: ProviderScope, text: Option<String>, encrypted: Option<String>, id: Option<String>, raw: Option<ProviderRawItem> }`，方法 `is_empty(&self) -> bool`；Responses `raw` 保存完整 reasoning output item 的原始片段
  - `BackendToolCallItem { scope: ProviderScope, id: String, name: String, raw: ProviderRawItem, summary: Option<String> }`；`raw` 永远是 provider 原始 item 的原始片段
  - `UserItem { content: String, images: Vec<String>, prompt_index: Option<u64> }`（新增字段均带 serde default/skip，旧 JSONL 可读）。本阶段不引入 `ContentPart`；Messages encoder 在 `images` 非空时直接拼 parts 数组
  - `UsageCompleteness { Missing, Partial, Complete }` 与 `TokenUsage { input_tokens: Option<u64>, output_tokens: Option<u64>, total_tokens: Option<u64>, cached_input_tokens: Option<u64>, reasoning_tokens: Option<u64>, completeness }`
  - `ConversationResponse { items: Vec<ConversationItem>, usage, stop_reason }`，删除 `content`/`tool_calls` 字段，方法 `text()`、`tool_calls()`、`assistant(content, tool_calls)`、`with_items(items)`。现码迁移面：`ConversationResponse {` **约 28 处**（含类型定义、`stream/mod.rs`、三套 accumulator `into_response`、`turn.rs:397`、`turn_loop.rs`/`cancel.rs`/`subscribe.rs`/`headless.rs`/`session_ui.rs`）、`.content` 约 19 处（生产：`turn.rs` 与 **`session/compact.rs:60-62`**）、`.tool_calls` 约 31 处、`ConversationRequest {` 约 24 处（含 **`chat/actor.rs:134` 与 `:203` 测试**、`chat/tests/persist.rs:146,204`、`shell/session/compact.rs:39-46`、budget/models/三套 encoder 与 SSE `req()`）。**不得漏掉 compact summarizer 与 chat actor。**
  - `ConversationRequest` 增加 `provider_scope: ProviderScope`；encoder 只能回放 `item.scope == req.provider_scope` 的 opaque item
  - `MAX_PROVIDER_ITEM_BYTES = 1 MiB`、`MAX_PROVIDER_STATE_PER_RESPONSE_BYTES = 8 MiB`、`ProviderStateError { InvalidRawItem { kind, id }, ItemTooLarge { kind, id, bytes, limit }, ResponseTooLarge { bytes, limit } }` 与统一 `provider_state_size_bytes`/validation helper；大小直接按 `ProviderRawItem::byte_len()` 计算，error 不持有/显示 raw，超限是错误而不是 truncation
  - `SamplerConfig.provider_scope: ProviderScope` 作为只读运行时事实；由 `derive_provider_scope(backend, explicit_provider_id, model, base_url)` 一次构造，sampler accumulator 与 `SessionWiring.provider_scope` 必须克隆同一值，不能分别从可漂移字段推断
  - `ApiBackend` 增加 `#[derive(Hash)]`（与现有 `Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize` 并列）

- [ ] **Step 1: 写失败测试（类型 + serde 兼容）**

在 `crates/nanobuild-types/src/conversation.rs` 的 `mod tests` 中追加：

```rust
fn scope(backend: ApiBackend, provider_id: &str, model: &str) -> ProviderScope {
    ProviderScope {
        backend,
        provider_id: provider_id.to_string(),
        model: model.to_string(),
    }
}

fn raw(json: &str) -> ProviderRawItem {
    ProviderRawItem::new(json.to_owned()).unwrap()
}

#[test]
fn reasoning_and_backend_tool_call_roundtrip() {
    let reasoning = ConversationItem::Reasoning(ReasoningItem {
        scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        text: Some("let me think".into()),
        encrypted: Some("sig-abc".into()),
        id: None,
        raw: None,
    });
    let line = serde_json::to_string(&reasoning).unwrap();
    assert!(line.contains(r#""type":"reasoning""#));
    assert_eq!(serde_json::from_str::<ConversationItem>(&line).unwrap(), reasoning);

    let btc = ConversationItem::BackendToolCall(BackendToolCallItem {
        scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
        id: "ws_1".into(),
        name: "web_search_call".into(),
        raw: raw(r#"{"type":"web_search_call","status":"completed"}"#),
        summary: Some("searched for rust".into()),
    });
    let line = serde_json::to_string(&btc).unwrap();
    assert_eq!(serde_json::from_str::<ConversationItem>(&line).unwrap(), btc);
}

#[test]
fn provider_state_size_limit_rejects_without_truncating() {
    // 上限按原始 UTF-8 JSON 片段字节数计；不能先 parse/serialize 后再计算。
    let ok_len = MAX_PROVIDER_ITEM_BYTES - 32;
    let ok_raw = raw(&format!(r#"{{"type":"web_search_call","pad":"{}"}}"#, "x".repeat(ok_len)));
    assert!(ok_raw.byte_len() <= MAX_PROVIDER_ITEM_BYTES);
    let item = ConversationItem::BackendToolCall(BackendToolCallItem {
        scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
        id: "ws_1".into(),
        name: "web_search_call".into(),
        raw: ok_raw,
        summary: None,
    });
    assert!(validate_provider_state_limits(std::slice::from_ref(&item)).is_ok());

    let original = raw(&format!(r#"{{"type":"web_search_call","pad":"{}"}}"#, "x".repeat(MAX_PROVIDER_ITEM_BYTES)));
    let oversized = ConversationItem::BackendToolCall(BackendToolCallItem {
        scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
        id: "ws_2".into(),
        name: "web_search_call".into(),
        raw: original.clone(),
        summary: None,
    });
    let error = validate_provider_state_limits(std::slice::from_ref(&oversized)).unwrap_err();
    assert!(matches!(error, ProviderStateError::ItemTooLarge { .. }));
    match oversized {
        ConversationItem::BackendToolCall(b) => assert_eq!(b.raw.as_json_str(), original.as_json_str()),
        other => panic!("{other:?}"),
    }
    assert!(!error.to_string().contains("pad"));
}

#[test]
fn provider_raw_item_is_byte_stable_through_jsonl() {
    let original = r#"{ "type":"reasoning", "n":1e+02, "z":0, "a":1 }"#;
    let item = ConversationItem::Reasoning(ReasoningItem {
        scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
        text: None,
        encrypted: None,
        id: None,
        raw: Some(raw(original)),
    });
    let line = serde_json::to_string(&item).unwrap();
    let loaded: ConversationItem = serde_json::from_str(&line).unwrap();
    match loaded {
        ConversationItem::Reasoning(r) => {
            assert_eq!(r.raw.unwrap().as_json_str().as_bytes(), original.as_bytes());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn provider_raw_item_deserialize_revalidates_object_without_echoing_payload() {
    // 手工 JSONL 注入 raw json 字符串 `"not-an-object"` 或损坏 JSON；反序列化返回 typed error。
    // Display/tracing 不得包含该字符串中的 sentinel。
}

#[test]
fn user_item_deserializes_legacy_and_new_jsonl_lines() {
    // 旧格式：content 为字符串，无 images
    let legacy: ConversationItem =
        serde_json::from_str(r#"{"type":"user","content":"hi"}"#).unwrap();
    assert_eq!(legacy, ConversationItem::user("hi"));
    // 新格式带 images
    let with_image: ConversationItem = serde_json::from_str(
        r#"{"type":"user","content":"look","images":["https://x/i.png"]}"#,
    )
    .unwrap();
    match with_image {
        ConversationItem::User(u) => {
            assert_eq!(u.content, "look");
            assert_eq!(u.images, vec!["https://x/i.png".to_string()]);
        }
        other => panic!("{other:?}"),
    }
    // images 为空时序列化不输出该字段（保持旧行稳定）
    let line = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
    assert!(!line.contains("images"));
}

#[test]
fn token_usage_authoritative_total_normalization() {
    let none = TokenUsage::default();
    assert_eq!(none.authoritative_context_total(), None);
    let partial = TokenUsage {
        input_tokens: Some(10),
        completeness: UsageCompleteness::Partial,
        ..Default::default()
    };
    assert_eq!(partial.authoritative_context_total(), None);
    let complete_without_total = TokenUsage {
        input_tokens: Some(10),
        output_tokens: Some(5),
        completeness: UsageCompleteness::Complete,
        ..Default::default()
    };
    assert_eq!(complete_without_total.authoritative_context_total(), Some(15));
    let explicit = TokenUsage {
        input_tokens: Some(10),
        output_tokens: Some(5),
        total_tokens: Some(42),
        completeness: UsageCompleteness::Complete,
        ..Default::default()
    };
    assert_eq!(explicit.authoritative_context_total(), Some(42));
}

#[test]
fn conversation_response_accessors() {
    let response = ConversationResponse::with_items(vec![
        ConversationItem::Reasoning(ReasoningItem {
            scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
            text: Some("thinking".into()),
            encrypted: None,
            id: None,
            raw: None,
        }),
        ConversationItem::assistant(
            "done",
            vec![ToolCall { id: "c1".into(), name: "bash".into(), arguments: "{}".into() }],
        ),
    ]);
    assert_eq!(response.text(), "done");
    assert_eq!(response.tool_calls().len(), 1);
}
```

注意：`ApiBackend` 已定义于 `crates/nanobuild-types/src/types.rs:9`，需在 tests 里 `use super::*; use crate::ApiBackend;`（`lib.rs` 已 re-export `types::*`，确认路径后调整）。**同一处给 `ApiBackend` 加上 `Hash`**，否则 `ProviderScope` 无法派生 `Hash`。`config.rs` 增加可选 `provider_id`；缺省 derivation 必须单测去除 URL query/userinfo，且不得把 API key/env header 纳入 scope 或日志。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p nanobuild-types`
Expected: 编译失败（`ReasoningItem` 等未定义）。

- [ ] **Step 3: 实现类型**

`crates/nanobuild-types/src/conversation.rs`：

```rust
use crate::ApiBackend;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationItem {
    System(SystemItem),
    User(UserItem),
    Assistant(AssistantItem),
    ToolResult(ToolResultItem),
    SystemReminder(SystemReminderItem),
    Reasoning(ReasoningItem),
    BackendToolCall(BackendToolCallItem),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserItem {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_index: Option<u64>,
}

/// Opaque state 的回放边界。provider_id 是非敏感稳定标识；不得放入 key、header、
/// 带 query/userinfo 的 URL。model 纳入 scope，避免同 provider 跨模型回放私有状态。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ProviderScope {
    pub backend: ApiBackend,
    pub provider_id: String,
    pub model: String,
}

/// Provider 返回的推理状态。`text` 可展示；`encrypted` 是不可解释的 opaque
/// state（Messages thinking signature / Responses encrypted_content）。`raw` 是
/// provider 原始 output item 的 JSON 片段，不得在捕获或持久化阶段清洗或规范化。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String", into = "String")]
pub struct ProviderRawItem {
    json: String,
}

impl ProviderRawItem {
    pub fn new(json: String) -> Result<Self, ProviderStateError> {
        let raw: &serde_json::value::RawValue = serde_json::from_str(&json)
            .map_err(|_| ProviderStateError::InvalidRawItem { kind: "unknown", id: None })?;
        let value: serde_json::Value = serde_json::from_str(raw.get())
            .map_err(|_| ProviderStateError::InvalidRawItem { kind: "unknown", id: None })?;
        if !value.is_object() {
            return Err(ProviderStateError::InvalidRawItem { kind: "unknown", id: None });
        }
        Ok(Self { json })
    }

    pub fn as_json_str(&self) -> &str { &self.json }
    pub fn byte_len(&self) -> usize { self.json.len() }
    pub fn parse_wire_copy(&self) -> Result<serde_json::Value, ProviderStateError> {
        serde_json::from_str(&self.json)
            .map_err(|_| ProviderStateError::InvalidRawItem { kind: "unknown", id: None })
    }
}

impl TryFrom<String> for ProviderRawItem {
    type Error = ProviderStateError;
    fn try_from(json: String) -> Result<Self, Self::Error> { Self::new(json) }
}
impl From<ProviderRawItem> for String {
    fn from(raw: ProviderRawItem) -> Self { raw.json }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReasoningItem {
    pub scope: ProviderScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<ProviderRawItem>,
}

impl ReasoningItem {
    pub fn is_empty(&self) -> bool {
        self.text.as_deref().unwrap_or("").is_empty()
            && self.encrypted.as_deref().unwrap_or("").is_empty()
            && self.raw.is_none()
    }
}

/// Provider 服务端已执行的工具 item（web search / code interpreter 等）。
/// `raw` 保存 provider 原始 item，回放时原样推给对应 backend，绝不交给本地工具执行。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackendToolCallItem {
    pub scope: ProviderScope,
    pub id: String,
    pub name: String,
    pub raw: ProviderRawItem,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UsageCompleteness {
    #[default]
    Missing,
    Partial,
    Complete,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default)]
    pub completeness: UsageCompleteness,
}

impl TokenUsage {
    /// 只有 adapter 明确标记 Complete 时才建立权威上下文基线。
    pub fn authoritative_context_total(&self) -> Option<u64> {
        if self.completeness != UsageCompleteness::Complete {
            return None;
        }
        let total = self.total_tokens.or_else(|| {
            Some(self.input_tokens?.saturating_add(self.output_tokens?))
        })?;
        (total > 0).then_some(total)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationResponse {
    pub items: Vec<ConversationItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
}

impl ConversationResponse {
    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            items: vec![ConversationItem::assistant(content, tool_calls)],
            usage: None,
            stop_reason: None,
        }
    }

    pub fn with_items(items: Vec<ConversationItem>) -> Self {
        Self { items, usage: None, stop_reason: None }
    }

    pub fn text(&self) -> String {
        self.items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::Assistant(a) if !a.content.is_empty() => Some(a.content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    pub fn tool_calls(&self) -> Vec<ToolCall> {
        self.items
            .iter()
            .flat_map(|item| match item {
                ConversationItem::Assistant(a) => a.tool_calls.clone(),
                _ => Vec::new(),
            })
            .collect()
    }
}
```

同文件的 `ConversationRequest` 增加 `provider_scope: ProviderScope`。该字段是运行时请求元数据，不从历史 item 推断；`ChatStateHandle::build_request` 由当前 session 配置显式传入。提供 constructor 从 `scope.model` 设置既有 `model` 字段，并用 debug assertion/测试保证二者一致，避免双字段漂移。所有既有构造点先使用测试 helper，不能写空 provider ID 作为生产默认值。

在 types 层集中定义 provider-state size helper：Reasoning 有 raw 时只按 `ProviderRawItem::byte_len()` 计一次，没有 raw 时按 encrypted bytes；BackendToolCall 按 raw 原始字节数，普通展示 text 不计入 opaque-state aggregate（仍受请求/SSE/JSONL 总体上限）。sampler/turn 在产生或接收单个 `Completed` response 时校验 per-item + 该 response aggregate；chat load/append 只复用 per-item 校验，不能把整段合法历史误套 8 MiB 的“单 response”上限。任何超限/无效 raw object 都返回 typed error，不能只丢 raw、只留 summary/text 或写入半轮 items。`Debug` 派生可以保留供测试比较，但 production tracing/error formatting 禁止输出完整 `ConversationItem`/raw/encrypted，只输出 redacted metadata。

`nanobuild-sampler::SamplerConfig` 增加同一份 `provider_scope: ProviderScope`；配置加载完成后校验 `scope.backend == api_backend && scope.model == model`。`SamplerHandle::spawn`、三个 accumulator 和 `AgentHost`/`TurnCtx` 都从这份值 clone。测试 helper 也必须显式构造 scope，避免生产路径继续只传 `model: String`。根 `serde_json` workspace dependency 改成 `{ version = "1", features = ["raw_value"] }`，Responses adapter 用 `RawValue` 从 SSE `data` 捕获嵌套 output item 的原始片段；`ProviderRawItem` 自身仍以字符串字段持久化，避免 JSONL load 规范化其内容。

fallback derivation 放在 `nanobuild-sampler/src/config.rs`，该 crate 的 Cargo 增加 `sha2.workspace = true`，复用已有 `reqwest::Url`：parse base URL 后清除 username/password/query/fragment，保留规范化 scheme/host/port/path；对 `backend + "\n" + sanitized_url` 做 SHA-256，输出如 `endpoint-<前16个hex>`。函数只返回 digest，不在错误或 tracing 中打印原始 URL；显式 `provider_id` trim 后不得为空。追加测试覆盖 query/userinfo/fragment 攫取不到 scope、同 endpoint 稳定、不同 host/port 不同、API key/header 完全不参与。无需给 nanobuild binary 增加 `sha2` 依赖。

同时更新现有构造函数：`ConversationItem::user` 需设置 `images: vec![]`、`prompt_index: None`；新增 `ConversationItem::indexed_user(content, prompt_index)`。修复本文件既有测试中所有直接构造 `UserItem`/`ConversationResponse { content, .. }` 的位置。旧 user JSONL 没有 `prompt_index` 时必须反序列化为 `None`。

- [ ] **Step 4: 运行类型测试通过**

Run: `cargo test -p nanobuild-types --lib`
Expected: PASS。此时只建立契约 checkpoint，不提交；立即继续 Task 2/3 完成所有调用方迁移。任何 Git commit 都必须保持 `cargo check --workspace` 通过。

- [ ] **Step 5: 写三个 encoder 的失败测试**

在 `crates/nanobuild-types/tests/messages.rs` 追加（沿用该文件已有的构造辅助风格）：

```rust
#[test]
fn reasoning_signature_replays_as_thinking_block() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
                text: Some("thinking".into()),
                encrypted: Some("sig-1".into()),
                id: None,
                raw: None,
            }),
            ConversationItem::assistant("answer", vec![]),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
    };
    let body = encode_messages(&req);
    let messages = body["messages"].as_array().unwrap();
    let assistant = messages.iter().find(|m| m["role"] == "assistant").unwrap();
    let content = assistant["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["thinking"], "thinking");
    assert_eq!(content[0]["signature"], "sig-1");
    assert_eq!(content[1], serde_json::json!({"type": "text", "text": "answer"}));
}

#[test]
fn foreign_backend_reasoning_is_skipped_not_leaked() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Responses, "openai", "gpt-test"), // 非 Messages scope
                text: Some("t".into()),
                encrypted: Some("e".into()),
                id: None,
                raw: Some(raw(r#"{"type":"reasoning","encrypted_content":"e"}"#)),
            }),
            ConversationItem::assistant("a", vec![]),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
    };
    let body = encode_messages(&req);
    let rendered = body["messages"].to_string();
    assert!(!rendered.contains("signature"));
    assert!(!rendered.contains(r#""thinking""#));
}
```

`crates/nanobuild-types/tests/responses.rs` 追加：

```rust
#[test]
fn reasoning_and_backend_tool_items_persist_raw_and_sanitize_only_wire_copy() {
    let raw_json = r#"{ "type":"reasoning", "id":"rs_1", "encrypted_content":"enc-1", "summary":[{"type":"summary_text","text":"thought"}], "status":"completed" }"#;
    let search_json = r#"{"type":"web_search_call","id":"ws_1","status":"completed"}"#;
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
                text: Some("thought".into()),
                encrypted: Some("enc-1".into()),
                id: Some("rs_1".into()),
                raw: Some(raw(raw_json)),
            }),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
                id: "ws_1".into(),
                name: "web_search_call".into(),
                raw: raw(search_json),
                summary: None,
            }),
            ConversationItem::assistant("done", vec![]),
        ],
        tools: vec![],
        model: "gpt-test".into(),
        provider_scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
    };
    let body = encode_responses(&req);
    let input = body["input"].as_array().unwrap();
    let reasoning = &input[1];
    assert_eq!(reasoning["type"], "reasoning");
    assert_eq!(reasoning["encrypted_content"], "enc-1");
    assert!(reasoning.get("status").is_none()); // output-only 字段必须剥离
    assert_eq!(input[2]["type"], "web_search_call");
    assert!(input[2].get("status").is_none());

    // encoder 不得反向修改持久化对象。
    let persisted = &req.items[1];
    match persisted {
        ConversationItem::Reasoning(r) => assert_eq!(r.raw.as_ref().unwrap().as_json_str(), raw_json),
        other => panic!("{other:?}"),
    }
}

#[test]
fn same_backend_different_provider_or_model_is_not_replayed() {
    let foreign_provider = ConversationItem::Reasoning(ReasoningItem {
        scope: scope(ApiBackend::Responses, "other", "model-b"),
        text: Some("secret-provider".into()),
        encrypted: Some("enc-p".into()),
        id: Some("rs_p".into()),
        raw: Some(raw(r#"{"type":"reasoning","encrypted_content":"enc-p"}"#)),
    });
    let foreign_model = ConversationItem::Reasoning(ReasoningItem {
        scope: scope(ApiBackend::Responses, "openai", "model-a"),
        text: Some("secret-model".into()),
        encrypted: Some("enc-m".into()),
        id: Some("rs_m".into()),
        raw: Some(raw(r#"{"type":"reasoning","encrypted_content":"enc-m"}"#)),
    });
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            foreign_provider,
            foreign_model,
            ConversationItem::assistant("kept", vec![]),
        ],
        tools: vec![],
        model: "model-b".into(),
        provider_scope: scope(ApiBackend::Responses, "openai", "model-b"),
    };
    let body = encode_responses(&req);
    let rendered = body["input"].to_string();
    assert!(!rendered.contains("secret-provider"));
    assert!(!rendered.contains("secret-model"));
    assert!(!rendered.contains("enc-p"));
    assert!(!rendered.contains("enc-m"));
    assert!(rendered.contains("kept"));
}
```

`crates/nanobuild-types/tests/chat_completions.rs` 追加：

```rust
#[test]
fn opaque_items_are_skipped_entirely() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::ChatCompletions, "openai-compatible", "m"),
                text: Some("t".into()),
                encrypted: None,
                id: None,
                raw: None,
            }),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
                id: "ws".into(),
                name: "web_search_call".into(),
                raw: raw("{}"),
                summary: Some("s".into()),
            }),
            ConversationItem::assistant("a", vec![]),
        ],
        tools: vec![],
        model: "m".into(),
        provider_scope: scope(ApiBackend::ChatCompletions, "openai-compatible", "m"),
    };
    let body = encode_chat_completions(&req);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2); // user + assistant，opaque items 全部跳过
}
```

Messages 额外增加 `foreign_backend_tool_summary_is_skipped_not_leaked`：构造 Responses scope 的 BackendToolCall 且 summary 含敏感 sentinel，断言 Messages wire 中不存在 sentinel。opaque/backend tool 的 foreign scope 一律跳过，禁止降级成 assistant text。

- [ ] **Step 6: 运行确认失败后实现 encoder**

Run: `cargo test -p nanobuild-types`（Expected: FAIL）

`conversation/messages.rs`：在 `for item in &req.items` 循环中引入 pending assistant content 缓冲，`Reasoning` 并入同一条 assistant 消息的 thinking block：

```rust
let mut pending_assistant: Vec<Value> = Vec::new();
let flush_assistant = |pending: &mut Vec<Value>, msgs: &mut Vec<Value>| {
    if !pending.is_empty() {
        msgs.push(json!({"role": "assistant", "content": pending.clone()}));
        pending.clear();
    }
};
```

在 `Assistant(a)` 分支：先 `flush_tools`，将 text/tool_use blocks append 到 `pending_assistant`（不再立即 push）；`User`/`SystemReminder`/`System` 分支依次 `flush_assistant`、`flush_tools` 后再输出；`ToolResult` 分支必须先 `flush_assistant` 再加入 `pending_tool_results`，确保 reasoning+assistant 永远先于对应 tool_result。新增：

```rust
ConversationItem::Reasoning(r) => {
    flush_tools(&mut pending_tool_results, &mut messages);
    if r.scope == req.provider_scope
        && r.scope.backend == ApiBackend::Messages
        && r.encrypted.as_deref().is_some_and(|signature| !signature.is_empty())
    {
        pending_assistant.push(json!({
            "type": "thinking",
            "thinking": r.text.clone().unwrap_or_default(),
            "signature": r.encrypted.clone().expect("checked above"),
        }));
    }
}
ConversationItem::BackendToolCall(b) => {
    flush_tools(&mut pending_tool_results, &mut messages);
    // Messages v1 不定义当前计划支持的 server-side replay item。
    // 包括同 backend/foreign backend 在内都不转换成 assistant text。
    let _ = b;
}
```

循环结束依次 `flush_assistant`、`flush_tools`。Messages 的 thinking replay 必须有非空 signature；同 scope 但只有 text、没有 signature 的 Reasoning 安全跳过，不能发送空 signature 或降级成 assistant text。User item 渲染：`content` 无 images 时保持字符串；有 images 时输出 `[{type:"text",..},{type:"image",source:{type:"url",url}}]` parts 数组。追加顺序测试 `[user, reasoning, assistant(tool_use), tool_result, user]`，断言 wire role/block 顺序正确；另测 text-only reasoning 被跳过。

`conversation/responses.rs`：`Reasoning(r)` 仅在 `r.scope == req.provider_scope && r.scope.backend == ApiBackend::Responses && !r.is_empty()` 时回放。`is_empty` 不算 `id`：只有 id、无 raw/text/encrypted 的 item 视为空并跳过（新捕获路径总会带 raw）。优先 clone `r.raw`；只有 legacy/newly synthesized item 没有 raw 时才从结构化字段构造：

```rust
let mut wire = match &r.raw {
    Some(raw) => raw.parse_wire_copy()?,
    None => {
    let mut item = json!({"type": "reasoning"});
    if let Some(id) = &r.id { item["id"] = json!(id); }
    if let Some(encrypted) = &r.encrypted { item["encrypted_content"] = json!(encrypted); }
    if let Some(text) = &r.text {
        item["summary"] = json!([{"type": "summary_text", "text": text}]);
    }
        item
    }
};
strip_responses_output_only_fields(&mut wire);
input.push(wire);
```

`BackendToolCall(b)` 同样只匹配完整 `ProviderScope`：调用 `b.raw.parse_wire_copy()` 得到临时 `Value`，再调用集中定义的 `strip_responses_output_only_fields(&mut wire)` 后入 input。严禁修改或重新序列化写回 `b.raw`。清洗函数是 **黑名单**：至少删除 `status` 与 `incomplete_details`；未知字段必须保留。fixture 同时断言 `status` 被剥离、`unknown_future_field` 仍在 wire 上。不能用“删除所有未知字段”的白名单破坏 forward compatibility。encoder 因 raw parse 变为 fallible；三个调用方必须传播 typed error，不能回退为丢弃 opaque item。

`conversation/chat_completions.rs`：`items_to_chat_messages` 改用 `filter_map`，对 `Reasoning`/`BackendToolCall` 返回 `None`；User 渲染保持 `u.content` 字符串（chat completions 不发送图片）。测试同时覆盖同 backend 不同 provider scope，确认 opaque state 不会仅因 wire shape 相同而回放。

- [ ] **Step 7: 更新 budget 估算并跑全量 types/sampler 测试**

`crates/nanobuild-sampler/src/budget.rs` `TokenEstimateBuilder::add_item` 追加两个分支：

```rust
ConversationItem::Reasoning(item) => {
    if let Some(raw) = &item.raw {
        self.add_text(raw.as_json_str());
    } else {
        if let Some(text) = &item.text { self.add_text(text); }
        if let Some(encrypted) = &item.encrypted { self.add_text(encrypted); }
    }
}
ConversationItem::BackendToolCall(item) => {
    self.add_text(item.raw.as_json_str());
}
```

`User(item)` 分支每张 image 追加固定 `self.add_text(&"i".repeat(1_200))`（约 300 token/张的保守常量，直接写字面量常量 `const IMAGE_ESTIMATE_CHARS: usize = 1_200;`）。

Run: `cargo test -p nanobuild-types -p nanobuild-sampler`
Expected: nanobuild-types PASS；若 sampler 尚未迁移，只运行 types 的定向测试并记录这是未提交的工作 checkpoint。不得把已知不可构建状态提交到 Git。

- [ ] **Step 8: 未提交 checkpoint**

Run: `cargo fmt --all -- --check && cargo test -p nanobuild-types`

Expected: PASS。保留工作树修改，继续 Task 2/3；首次提交在 Task 3 workspace 全绿之后创建。

---

### Task 2: Sampler 三个 accumulator 产出 items

**Files:**
- Modify: `crates/nanobuild-sampler/src/stream/messages.rs`
- Modify: `crates/nanobuild-sampler/src/stream/responses.rs`
- Modify: `crates/nanobuild-sampler/src/stream/chat_completions.rs`
- Modify: `crates/nanobuild-sampler/src/stream/mod.rs`（`into_response` 删除或改为辅助）
- Modify: `crates/nanobuild-sampler/src/actor.rs`（accumulator 构造处、`apply_sse`、`Terminal`、tests）
- Test: `crates/nanobuild-sampler/tests/{messages_sse,responses_sse,chat_completions_sse}.rs`（文件名以实际存在为准）

**Interfaces:**
- Consumes: Task 1 的 `ReasoningItem`、`BackendToolCallItem`、`ConversationResponse::with_items`。
- Produces: 三个 accumulator 的 `into_response() -> Result<ConversationResponse, ProviderStateError>`，items 按 provider 输出顺序排列；既有 Delta 不变，超限通过既有 failed/error sampling 终态上报。
- 三个 accumulator 均以当前 `ProviderScope` 构造（`new(scope)`），不得只从 `ApiBackend` 推断 provider；actor 从同一份 sampler runtime config 同时构造 `ConversationRequest.provider_scope` 与 accumulator scope。
- `SseParser` 增加 `MAX_SSE_EVENT_BYTES = 16 MiB`，`push/finish` 返回 Result；无换行 buffer 或单 event 一旦超限立即清空并返回 typed error，防止在 provider-state validation 前无限增长
- `SseParser` 产出 `ParsedSseEvent { event: String, raw_data: String, value: serde_json::Value }`（或等价借用结构）；Responses accumulator 必须拿到 `raw_data` 才能用 `RawValue` 捕获嵌套 item 的原始词法片段，不能让公共 parser 只返回已经规范化的 `Value`。Messages/ChatCompletions 可继续只消费 `value`
- `SamplingError` 增加不可重试的 `Protocol { kind, bytes, limit }`（或同等命名）变体，SSE/provider-state 超限映射到它，不能塞进 `Transport` 以免被重试。error Display/Debug 不含 payload

- [ ] **Step 1: 写 Messages 失败测试**

在 messages 的 SSE 测试文件中追加（构造 `message_start` → thinking block（`thinking_delta` + `signature_delta`）→ text block → `message_delta`(usage/stop) → `message_stop` 的 fixture）：

```rust
#[test]
fn thinking_signature_is_captured_into_reasoning_item() {
    // fixture events: content_block_start{index:0,type:thinking},
    // content_block_delta{index:0,thinking_delta:"deep"},
    // content_block_delta{index:0,signature_delta:"sig-9"},
    // content_block_stop{index:0},
    // content_block_start{index:1,type:text}, text_delta "answer", message_delta stop_reason=end_turn
    let response = run_messages_stream(fixture); // 复用该文件现有的驱动辅助
    assert_eq!(response.items.len(), 2);
    match &response.items[0] {
        ConversationItem::Reasoning(r) => {
            assert_eq!(r.scope, scope(ApiBackend::Messages, "anthropic", "claude-test"));
            assert_eq!(r.text.as_deref(), Some("deep"));
            assert_eq!(r.encrypted.as_deref(), Some("sig-9"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(response.text(), "answer");
    assert!(!response.text().contains("deep")); // thinking 不泄漏进正文
}
```

同时给 `stream/mod.rs` 增加 parser 测试：连续 16 MiB+1 无换行 bytes、以及超长单条 `data:` event 都返回 `SseEventTooLarge`；错误格式不回显 payload。

（若现有测试文件没有 `run_messages_stream` 辅助，则直接实例化 `MessagesAccumulator`，逐个 `apply(event, &data)` 后断言 `into_response()`——以此为准，更简单。）

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p nanobuild-sampler`
Expected: 编译失败或新测试 FAIL。

- [ ] **Step 3: 实现 MessagesAccumulator**

`stream/messages.rs`：

```rust
pub struct MessagesAccumulator {
    pub content: String,
    pub text_blocks: HashMap<u32, String>,
    pub tools: Vec<AccumTool>,
    pub blocks: HashMap<u32, BlockKind>,
    pub tool_slots: HashMap<u32, usize>,
    pub thinking: HashMap<u32, String>,
    pub signatures: HashMap<u32, String>,
    pub block_order: Vec<u32>,
    pub saw_output: bool,
    pub stopped: bool,
    pub usage: Option<TokenUsage>,
    pub stop_reason: Option<StopReason>,
    pub scope: ProviderScope,
}
```

因此不再 derive `Default`；实现 `MessagesAccumulator::new(scope: ProviderScope)` 并断言/返回错误说明 scope backend 不是 Messages 的配置错误。Responses/ChatCompletions accumulator 同理。

- `content_block_start`：所有分支 `if !self.blocks.contains_key(&index) { self.block_order.push(index); }`；`"thinking"` 分支额外 `self.thinking.insert(index, String::new());`，`"text"` 分支初始化 `text_blocks[index]`。
- text delta 同时追加到现有聚合 `content`（UI/兼容 fallback）与对应 `text_blocks[index]`；不能只留一个全局字符串，否则无法保持 text/reasoning/tool block 的相对顺序。
- `content_block_delta` 的 `"thinking_delta"` 分支改为：追加到 `self.thinking.entry(index).or_default()`，继续发 `Delta::Thinking`。新增分支：

```rust
Some("signature_delta") => {
    let signature = delta["signature"].as_str().unwrap_or("");
    if !signature.is_empty() {
        self.signatures.entry(index).or_default().push_str(signature);
    }
    vec![]
}
```

- usage 归一化（`message_start`/`message_delta` 合并）：必须观察到 `input_tokens` 与 `output_tokens` 才可能 Complete。Anthropic 的 `input_tokens` 是 **未命中 cache 的部分**（Grok `events.rs` 注释）；`cache_read_input_tokens` + `cache_creation_input_tokens` 用 saturating add 并入 `TokenUsage.input_tokens` 作为 compact 用的全量输入，并把 `cache_read_input_tokens` 写入 `cached_input_tokens`。**不要**在 Responses/ChatCompletions 上做同样加法（那些协议的 `input_tokens`/`prompt_tokens` 已是全量）。必需 input/output 缺任一标 Partial；全字段缺失或所有已出现计数均为 0 标 Missing。字段“是否出现”与数值分开跟踪，不能因 Rust 缺省 0 推断完整性。

  锁死数字的 SSE fixture（Task 2 测试必写）：

  ```text
  Messages message_start.usage: input_tokens=10, cache_read_input_tokens=5, cache_creation_input_tokens=3
  message_delta.usage: output_tokens=2
  → TokenUsage { input_tokens: Some(18), output_tokens: Some(2), cached_input_tokens: Some(5), completeness: Complete }
  → authoritative_context_total() == Some(20)

  Responses usage: input_tokens=100, output_tokens=4, input_tokens_details.cached_tokens=20
  → TokenUsage { input_tokens: Some(100), output_tokens: Some(4), cached_input_tokens: Some(20), completeness: Complete }
  → authoritative_context_total() == Some(104)   // 100+4，不把 20 再加进 input

  ChatCompletions usage: prompt_tokens=50, completion_tokens=6, prompt_tokens_details.cached_tokens=10
  → input_tokens=Some(50), cached_input_tokens=Some(10), completeness: Complete
  → authoritative_context_total() == Some(56)
  ```
- `into_response` 重写为按 `block_order` 组装：

```rust
pub fn into_response(self) -> Result<ConversationResponse, ProviderStateError> {
    let mut items: Vec<ConversationItem> = Vec::new();
    let mut pending_text = String::new();
    let mut pending_tools: Vec<ToolCall> = Vec::new();
    let flush_assistant = |items: &mut Vec<ConversationItem>, text: &mut String, tools: &mut Vec<ToolCall>| {
        if !text.is_empty() || !tools.is_empty() {
            items.push(ConversationItem::assistant(
                std::mem::take(text),
                std::mem::take(tools),
            ));
        }
    };
    for index in &self.block_order {
        match self.blocks.get(index) {
            Some(BlockKind::Thinking) => {
                flush_assistant(&mut items, &mut pending_text, &mut pending_tools);
                let text = self.thinking.get(index).cloned().filter(|t| !t.is_empty());
                let encrypted = self.signatures.get(index).cloned().filter(|s| !s.is_empty());
                if text.is_some() || encrypted.is_some() {
                    items.push(ConversationItem::Reasoning(ReasoningItem {
                        scope: self.scope.clone(),
                        text,
                        encrypted,
                        id: None,
                        raw: None,
                    }));
                }
            }
            Some(BlockKind::Text) => {
                if let Some(text) = self.text_blocks.get(index) {
                    pending_text.push_str(text);
                }
            }
            Some(BlockKind::Tool) => {
                if let Some(&slot) = self.tool_slots.get(index) {
                    if let Some(tool) = self.tools.get(slot) {
                        pending_tools.push(ToolCall {
                            id: tool.id.clone(),
                            name: tool.name.clone(),
                            arguments: tool.arguments.clone(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    flush_assistant(&mut items, &mut pending_text, &mut pending_tools);
    if self.block_order.is_empty() && (!self.content.is_empty() || self.saw_output) {
        // 仅给缺失 block 事件的兼容 stream 使用，不能和已排序 blocks 重复文本。
        items.push(ConversationItem::assistant(self.content, vec![]));
    }
    let response = ConversationResponse {
        items,
        usage: self.usage,
        stop_reason: self.stop_reason,
    };
    validate_provider_state_limits(&response.items)?;
    Ok(response)
}
```

（实现时以 clippy 干净为准。关键不变量：items 严格遵循 `block_order`；遇到 Reasoning 前 flush 已累积 Assistant 段；`ConversationResponse::text/tool_calls` 可聚合多个 Assistant item，因此 UI 行为不变。测试增加 text→thinking→text 的人工兼容 fixture，确保即使非典型 provider 顺序也不被重排。）

- [ ] **Step 4: 实现 ResponsesAccumulator**

`stream/responses.rs`：`response.completed` / `response.incomplete` 分支除现有 usage/stop 外，解析 `data["response"]["output"]` 重建 items；不能只从已经解析的 `serde_json::Value` 生成 raw。对原始 SSE `data:` 字符串额外反序列化最小 mirror struct（`response.output: Vec<Box<RawValue>>`，done event 为 `item: Box<RawValue>`），先把每个 `RawValue::get()` 逐字节复制进 `ProviderRawItem`，再解析一份 `Value` 用于类型分派。定义 `CapturedOutputItem { raw: ProviderRawItem, value: serde_json::Value }`，`items_from_output` 接收它；不得在 sampler 删除 `status`、未知字段或重新序列化 raw：

```rust
fn items_from_output(
    scope: &ProviderScope,
    output: &[CapturedOutputItem],
) -> Vec<ConversationItem> {
    let mut items = Vec::new();
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let flush_assistant = |items: &mut Vec<ConversationItem>, text: &mut String, tools: &mut Vec<ToolCall>| {
        if !text.is_empty() || !tools.is_empty() {
            items.push(ConversationItem::assistant(
                std::mem::take(text),
                std::mem::take(tools),
            ));
        }
    };
    for captured in output {
        let item = &captured.value;
        match item["type"].as_str() {
            Some("reasoning") => {
                flush_assistant(&mut items, &mut text, &mut tool_calls);
                let encrypted = item["encrypted_content"].as_str().map(str::to_string);
                let summary_text = item["summary"]
                    .as_array()
                    .map(|parts| {
                        parts.iter()
                            .filter_map(|p| p["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .filter(|t| !t.is_empty());
                // 即使当前 adapter 不认识任何结构化字段，也必须保留 raw-only reasoning。
                items.push(ConversationItem::Reasoning(ReasoningItem {
                    scope: scope.clone(),
                    text: summary_text,
                    encrypted,
                    id: item["id"].as_str().map(str::to_string),
                    raw: Some(captured.raw.clone()),
                }));
            }
            Some("message") => {
                if let Some(parts) = item["content"].as_array() {
                    for part in parts {
                        if part["type"].as_str() == Some("output_text") {
                            text.push_str(part["text"].as_str().unwrap_or(""));
                        }
                    }
                }
            }
            Some("function_call") => {
                tool_calls.push(ToolCall {
                    id: item["call_id"].as_str().unwrap_or("").to_string(),
                    name: item["name"].as_str().unwrap_or("").to_string(),
                    arguments: item["arguments"].as_str().unwrap_or("").to_string(),
                });
            }
            Some(_) => {
                // web_search_call / code_interpreter_call 等服务端 item
                flush_assistant(&mut items, &mut text, &mut tool_calls);
                items.push(ConversationItem::BackendToolCall(BackendToolCallItem {
                    scope: scope.clone(),
                    id: item["id"].as_str().unwrap_or("").to_string(),
                    name: item["type"].as_str().unwrap_or("").to_string(),
                    raw: captured.raw.clone(),
                    summary: None,
                }));
            }
            None => {}
        }
    }
    flush_assistant(&mut items, &mut text, &mut tool_calls);
    items
}
```

`into_response` 改为返回 `Result<ConversationResponse, ProviderStateError>`：`match self.output_items { Some(items) => ConversationResponse { items, usage, stop_reason }, None => 用 self.content/tools 构造单个 Assistant item }`，返回前统一执行 per-item/aggregate size validation。三个 accumulator/`StreamSession::into_response` 与 Terminal 完成路径同步迁移；超限发出 `SamplingEvent::Failed`，shell 不持久化该轮的部分 response items。`output_items: Option<Vec<ConversationItem>>` 在 completed/incomplete 分支设置：raw mirror 的 `response.output` 存在则构造 `CapturedOutputItem` 后调 `items_from_output`；普通 `Value` 只负责 usage/stop 等字段。`items_from_output` 遇到 Reasoning/BackendToolCall 前先 flush 已累积的 Assistant text/function calls，循环末再 flush，因此交错 output 不会被搬到末尾；`text()`/`tool_calls()` 继续聚合多个 Assistant item。同时处理 `response.output_item.done`，按 output index 缓存完整 `CapturedOutputItem`；若 terminal response 缺少 output，则按 index 使用 done-item 缓存，最后才降级为 content/tools。测试必须覆盖 terminal output 缺失但 reasoning/backend tool done event 存在，不能静默丢 opaque state；测试 raw 中包含非规范空白、`1e+02` 和刻意键顺序，断言 SSE → JSONL → load 后 `as_json_str().as_bytes()` 完全一致。usage 归一化：Responses 原生 `input_tokens` 已是全量，**不要**把 `cached_tokens` 再加进 input；只读 `/usage/input_tokens_details/cached_tokens` 填 `cached_input_tokens`。只有 input/output（或 provider total）字段完整出现时标 `UsageCompleteness::Complete`，字段缺失为 Partial，全 0 为 Missing。数字 fixture 见 Step 3 表。

- [ ] **Step 5: 实现 ChatCompletionsAccumulator**

`stream/chat_completions.rs`：新增字段 `pub reasoning: String`；`reasoning_content` 分支同时 `self.reasoning.push_str(text)`；usage 分支用字段存在性填 `Option<u64>`，读 `prompt_tokens_details.cached_tokens` 填 `cached_input_tokens`。`prompt_tokens` 与 `completion_tokens` 均存在（或显式有效 total）才标 Complete，缺任一为 Partial，全部缺失/全 0 为 Missing；`into_response`：

```rust
pub fn into_response(self) -> Result<ConversationResponse, ProviderStateError> {
    let mut items = Vec::new();
    if !self.reasoning.is_empty() {
        items.push(ConversationItem::Reasoning(ReasoningItem {
            scope: self.scope.clone(),
            text: Some(self.reasoning),
            encrypted: None,
            id: None,
            raw: None,
        }));
    }
    let tools: Vec<ToolCall> = self.tools.into_iter().map(AccumTool::into_tool_call).collect();
    // 与 Messages flush 相同：无 text、无 tools 时不制造 Assistant("")。
    // 否则空 CC 流会变成 Completed + JSONL 空 assistant，破坏现码 TurnOutcome::Empty（turn.rs:162-164）。
    if !self.content.is_empty() || !tools.is_empty() {
        items.push(ConversationItem::assistant(self.content, tools));
    }
    let response = ConversationResponse { items, usage: self.usage, stop_reason: self.stop_reason };
    validate_provider_state_limits(&response.items)?;
    Ok(response)
}
```

加测试 `empty_chat_completions_response_has_no_items`：无 reasoning/content/tools → `items.is_empty()`。shell 侧 `empty_chat_completions_is_turn_empty`：scripted 空 items → `TurnOutcome::Empty`，JSONL 无新 Assistant。

- [ ] **Step 6: 清理 `into_response` 自由函数并修复 actor.rs**

`stream/mod.rs`：删除 `pub fn into_response`（三个 accumulator 不再引用它），并把 `SseParser::push/finish` 迁移为 fallible API；`drain_sse`/retry 路径把超限映射为不可重试的 `SamplingError::Protocol`，日志只记 size。全 workspace `cargo build`，一次性改完所有 `ConversationResponse {` / `.content` / `.tool_calls` / `ConversationRequest {` 字面量，包括：

- 生产：`turn.rs`、**`session/compact.rs:39-46`（补 `provider_scope: ctx.provider_scope.clone()`）与 `:60-62`（`response.text()`）**、**`chat/actor.rs:134` 与 `commands.rs` 的 `BuildRequest`**、`sampler/actor.rs`、`scripted.rs`
- 测试：`chat/actor.rs:203`、`chat/tests/persist.rs:146,204`、`turn.rs:397`、`turn_loop.rs`、`cancel.rs`、`subscribe.rs`、`crates/nanobuild/tests/{headless,session_ui}.rs`、三套 SSE `req()`、types encoder 测试、budget 测试、`models.rs`

不得留下 `response.content` 字段访问。SamplerConfig 没有 `Default`，14 处 struct literal 都要显式加 `provider_scope`。

- [ ] **Step 7: 补齐 Responses 与 ChatCompletions 测试并全量运行**

Responses 测试：fixture `response.completed` 的 `output = [reasoning(含 encrypted_content、非规范空白/数字词法与未知 future 字段), function_call, message]`，断言 items 中 reasoning 在前、末尾单个 assistant 携带 text+tool_calls；`web_search_call` → BackendToolCall，SSE raw 片段经 JSONL/load 后逐字节不变且仍含 status/未知字段；encoder 解析出的 wire copy 才移除 output-only 字段，persisted `ProviderRawItem` 不变。另测 terminal output 缺失时从 `response.output_item.done` raw 缓存恢复，以及 1 MiB/8 MiB 边界与超限整轮 Failed（无 JSONL partial items、错误日志不含 raw sentinel）。ChatCompletions 测试：`reasoning_content` → Reasoning{text} 在 Assistant 之前，`text()` 不含 reasoning。

另加 raw-only reasoning fixture（只有 `type/id/status/unknown_future_field`，无 summary/encrypted_content），断言仍产生 `ReasoningItem { raw: Some(..) }`，JSONL 往返后 `is_empty()==false`，匹配 scope 的 Responses encoder 能回放；不得因当前版本不认识字段而丢弃整个 provider item。

Run: `cargo test -p nanobuild-sampler`
Expected: PASS。

- [ ] **Step 8: 未提交 checkpoint**

Run: `cargo check --workspace`

Expected: 若仍有 shell/chat 调用方依赖旧 `ConversationResponse` 字段，继续 Task 3 修复；不得提交失败状态。Task 3 结束时统一提交契约、sampler、持久化与所有调用方。

---

### Task 3: Shell 持久化 provider items + compact 兼容

**Files:**
- Modify: `crates/nanobuild-chat/src/{handle,actor,commands}.rs`（`BuildRequest` 改为 `provider_scope: ProviderScope`）
- Modify: `crates/nanobuild-chat/src/persist.rs`（`fill_missing_tool_results` 跨过 Reasoning/BackendToolCall）
- Modify: `crates/nanobuild-chat/src/compact.rs`（`split_for_compact` 回归）
- Modify: `crates/nanobuild-chat/tests/persist.rs`（`build_request` 新签名；本 Task 还没有 JSONL header）
- Modify: `crates/nanobuild-shell/src/session/turn.rs`
- Modify: `crates/nanobuild-shell/src/{lib.rs,host.rs,session/mod.rs}`（`pub use SessionWiring`；`new_session*` 接收 caller wiring）
- Modify: `crates/nanobuild-shell/src/session/compact.rs`（`format_item` 两新变体；summarizer `ConversationRequest` 补 `provider_scope`；采样结果改 `response.text()`）
- Modify: `crates/nanobuild-shell/src/session/tool_calls.rs`（仅当编译需要）
- Modify: `crates/nanobuild/src/{lib,session_ui}.rs`（`new_session_with_max_turns` 补 `wiring` 实参；`/clear` 同一 wiring）
- Modify: `crates/nanobuild/tests/{headless,session_ui}.rs`、`crates/nanobuild-shell/tests/{turn_loop,cancel,subscribe}.rs`（`SessionWiring` / Response accessors）
- Test: `crates/nanobuild-shell/src/session/turn.rs` tests / 新增集成测试

**Interfaces:**
- Consumes: Task 1/2 的类型与 `ConversationResponse.items`。
- Produces: `ChatStateHandle::push_item(item: ConversationItem)`；turn 完成后 items 按序入库。
- Produces: `SessionWiring { provider_scope: ProviderScope }` 与 `SessionWiring::new(scope)`。`finish_session` / `new_session` / `new_session_with_max_turns` / `new_session_with_handles*` **全部**接收 `wiring: SessionWiring`。`new_session_with_max_turns` **禁止**在内部 `SessionWiring::new(scope)` 丢掉 caller 字段：只把 `wiring.provider_scope` 覆盖为 `sampler.provider_scope.clone()`（sampler 是 scope 单一来源），policy/rewind 原样保留。现码生产入口全走 `new_session_with_max_turns`（`lib.rs:144`、`session_ui.rs:154` 启动、`session_ui.rs:643` `/clear`），测试入口还有 `new_session`（`headless.rs:188`、`session_ui.rs:700`、`subscribe.rs:205`）。Task 5/7 只往结构加字段并扩展 `new()` 默认值，保留 `with_policy`/`with_rewind`。`TurnCtx` 存 `provider_scope`，不再另存可漂移的 `model: String`。`nanobuild-shell/src/lib.rs` `pub use host::SessionWiring`。
- Produces: `fill_missing_tool_results` 扫描 Assistant 的 tool_calls 时跳过中间的 Reasoning/BackendToolCall，继续匹配随后的 ToolResult；不得在 provider item 处提前结束并合成虚假 `interrupted`。

- [ ] **Step 1: 写失败测试（全链路往返）**

在 `crates/nanobuild-shell/src/session/turn.rs` 的 tests 模块追加（复用现有 `scripted_handle` + `AgentHost::new_session_with_handles` 模式）：

```rust
fn scripted_items(items: Vec<ConversationItem>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::with_items(items),
    }])
}

#[tokio::test]
async fn reasoning_items_are_persisted_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("s.jsonl"), "sys".into()).await.unwrap();
    let reasoning = ConversationItem::Reasoning(ReasoningItem {
        scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        text: Some("t".into()),
        encrypted: Some("sig".into()),
        id: None,
        raw: None,
    });
    let (sampler, _) = scripted_handle(vec![scripted_items(vec![
        reasoning.clone(),
        ConversationItem::assistant("done", vec![]),
    ])]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(scope(ApiBackend::Messages, "anthropic", "claude-test")),
    );
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt { prompt_id: "p1".into(), text: "hi".into(), respond_to: tx });
    assert_eq!(
        timeout(Duration::from_secs(2), rx).await.unwrap().unwrap(),
        TurnOutcome::Completed { final_text: "done".into() }
    );
    let items = chat.items().await.unwrap();
    let kinds: Vec<&str> = items.iter().map(|i| match i {
        ConversationItem::System(_) => "system",
        ConversationItem::User(_) => "user",
        ConversationItem::Reasoning(_) => "reasoning",
        ConversationItem::Assistant(_) => "assistant",
        _ => "other",
    }).collect();
    assert_eq!(kinds, vec!["system", "user", "reasoning", "assistant"]);
    // JSONL 重载后保持 scope 与 opaque bytes 一致
    let reloaded = ChatStateHandle::load(dir.path().join("s.jsonl"), "sys".into()).await.unwrap();
    assert_eq!(reloaded.items().await.unwrap(), items);
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p nanobuild-shell reasoning_items_are_persisted_in_order`
Expected: FAIL（reasoning 未持久化）。

- [ ] **Step 3: 实现 push_item 与 turn.rs 持久化**

`crates/nanobuild-chat/src/handle.rs`：

```rust
pub async fn push_item(&self, item: ConversationItem) -> ChatResult<()> {
    self.push(item).await
}
```

`crates/nanobuild-shell/src/session/turn.rs`：将两个 `push_assistant` 分支（:162-190）替换为统一的 items 持久化。**仅有 Reasoning/BackendToolCall、没有可见文本的响应是 Completed，不得先 push 再 Empty：**

```rust
let final_text = response.text();
let tool_calls = response.tool_calls();
if let Err(error) = validate_provider_state_limits(&response.items) {
    return TurnOutcome::Error { message: error.to_string() };
}
// 只看 items：空 CC 流 items=[] → Empty；[Reasoning] → Completed。
// 不要用 final_text.is_empty() 兼判，以免空 Assistant 被当成 Completed。
if response.items.is_empty() {
    return TurnOutcome::Empty;
}
for item in response.items {
    if let Err(error) = ctx.chat.push_item(item).await {
        return persistence_outcome(&ctx.events, error);
    }
}
if tool_calls.is_empty() {
    return TurnOutcome::Completed { final_text };
}
```

追加测试 `reasoning_only_response_is_completed_not_empty`：scripted items = `[Reasoning]`（无 assistant text）→ `TurnOutcome::Completed { final_text: "" }`，JSONL 含 reasoning，不返回 Empty。`backend_tool_only_response_is_persisted` 同理。`empty_items_response_is_turn_empty`：`with_items(vec![])` → `TurnOutcome::Empty`，JSONL 无新 Assistant。

后续 `step_tool_name`/`is_true_noop_step`/`execute_tool_calls` 改用上面的 `tool_calls` 局部变量。`session/compact.rs` 的 `format_item`（现码 :156）为两个新变体补充分支：`Reasoning → "[reasoning]"` + text（若有），`BackendToolCall → summary 或 name`。summarizer 的 `ConversationRequest { model: ctx.model.clone(), ... }` 改为 `provider_scope: ctx.provider_scope.clone()`；`response.content` 改为 `response.text()`。

`persist.rs` `fill_missing_tool_results`：Assistant 带 tool_calls 时，从下一 index 起跳过 Reasoning/BackendToolCall 再收集连续 ToolResult；provider item 不得截断扫描或触发虚假 `interrupted`。加测试：`[Assistant(tools), Reasoning, ToolResult]` load 后不合成多余 interrupted。

size validation 必须发生在任何 `push_item` 之前，因此 scripted/custom sampler 即使绕过标准 accumulator 也不会因第二个超限 item 留下前半批 JSONL；错误展示只含 item type/id/bytes，不含 raw/encrypted sentinel。

恢复/切换 provider 时增加回归：同一 JSONL 用相同 ProviderScope build_request 时 opaque item 原样回放；仅 provider_id 或 model 变化时 encoder 跳过 opaque item，但普通 user/assistant/tool history 不变。日志只记录 scope 标识，不记录 base URL query、header 或凭据。

`host.rs` 引入：

```rust
#[derive(Clone)]
pub struct SessionWiring {
    pub provider_scope: ProviderScope,
}

impl SessionWiring {
    pub fn new(provider_scope: ProviderScope) -> Self {
        Self { provider_scope }
    }
}
```

`nanobuild-shell/src/lib.rs` 增加 `pub use host::{AgentHost, HostError, SessionWiring};`。

`finish_session` 的 `model: String` 换成 `wiring: SessionWiring`。`new_session` / `new_session_with_max_turns` / `new_session_with_handles*` 都接收 `wiring: SessionWiring`（不要在 host 内部 `SessionWiring::new` 覆盖 caller）。`new_session_with_max_turns`：

```rust
pub async fn new_session_with_max_turns(
    cwd: PathBuf,
    definition: AgentDefinition,
    sampler: SamplerConfig,
    permission: Arc<dyn PermissionHandle>,
    resume_path: Option<PathBuf>,
    max_turns: Option<u32>,
    mut wiring: SessionWiring,
) -> Result<SessionHandle, HostError> {
    wiring.provider_scope = sampler.provider_scope.clone(); // 保留 caller 的 policy/rewind
    let cwd = tokio::fs::canonicalize(cwd).await?;
    // ... 现有 chat spawn/load ...
    let sampler = SamplerHandle::spawn(sampler);
    Ok(finish_session(cwd, built, sampler, chat, permission, wiring, max_turns))
}
```

`new_session(...)` 同样接收 `wiring` 并转调。14+ 测试调用点改 `SessionWiring::new(scope(...))`。生产 `lib.rs:144`、`session_ui.rs:154`、`session_ui.rs:643`（`/clear`）本 Task 先传 `SessionWiring::new(scope)`；Task 5 再换成 `with_policy`。`TurnCtx` 存 `provider_scope`。`build_request` 最终只接收 `ProviderScope`。`commands.rs` `BuildRequest { provider_scope: ProviderScope, ... }`；`actor.rs:134` 写入 `ConversationRequest { provider_scope, model: provider_scope.model.clone(), ... }`。

- [ ] **Step 4: 运行测试通过 + workspace 全绿**

Run: `cargo test --workspace`
Expected: PASS（此步结束 Task 1–3 契约单元完整落地，workspace 必须全绿）。

- [ ] **Step 5: 补 compact 无孤立 item 回归测试**

在 `crates/nanobuild-chat/src/compact.rs` tests 追加：items 序列 `[system, user(u1), Reasoning, assistant(a1), user(u2), assistant(a2)]`，`split_for_compact(items, 1)` 断言 `split.tail[0]` 是 User。再追加 compact **之后**的会话形状测试：prefix 被摘要替换后，tail 仍以 User 开头，不得出现「摘要 assistant + 孤立 Reasoning」；reasoning-only 已完成 turn 的 User 后面可以跟 Reasoning，摘要文本只含 `[reasoning]` 标记而不复制 encrypted/raw。

Run: `cargo test -p nanobuild-chat`
Expected: PASS。

- [ ] **Step 6: Commit**

```bash
git add Cargo.toml crates/nanobuild-types crates/nanobuild-sampler crates/nanobuild-chat crates/nanobuild-shell crates/nanobuild/src/config.rs crates/nanobuild/src/lib.rs crates/nanobuild/src/session_ui.rs crates/nanobuild/tests
git status --short
git diff --cached --name-only
git diff --cached --check
cargo check --workspace
git commit -m "feat: preserve provider-scoped reasoning through session turns"
```

`git add crates/nanobuild-chat` 必须包含 `actor.rs`、`commands.rs`、`tests/persist.rs`，不能只加 handle/compact/persist。确认 staged 名单含这些路径后再 commit。

---

### Task 4: TokenLedger 权威 usage 闭环 + meta sidecar

**Files:**
- Create: `crates/nanobuild-chat/src/usage.rs`
- Modify: `crates/nanobuild-chat/Cargo.toml`（增加 `serde = { workspace = true, features = ["derive"] }`；现码只有 `serde_json`，否则 TokenLedger/SessionMeta 无法派生）
- Modify: `crates/nanobuild-chat/src/{lib,actor,commands,handle,persist}.rs`
- Modify: `crates/nanobuild-shell/src/session/{turn,compact}.rs`
- Test: `crates/nanobuild-chat/src/usage.rs` tests、shell turn tests

**Interfaces:**
- Produces:
  - `persist::SCHEMA_VERSION: u32 = 2`（本 Task 就定义；JSONL header 在 Task 6 写入，但 `SessionMeta.schema_version` 必须写这个常量，禁止 `Default` 的 0 与 JSONL 的 2 混用）
  - `TokenLedger { authoritative_total: Option<u64>, estimate_at_last_response: u64, estimated_since_model: u64, last_usage_completeness: UsageCompleteness, usage_anchor_item_count: u64 }`（Serialize/Deserialize/Default/Clone/Debug/PartialEq）
  - `TokenLedger::record_usage(&mut self, usage: &TokenUsage, current_estimate: u64, current_item_count: u64)`；只有 Complete usage 更新 authoritative_total/anchor，Partial/Missing 清除 authoritative_total 并回到纯估算
  - `TokenLedger::effective_input_tokens(&self, full_estimate: u64) -> u64`
  - `TokenLedger::reseed_after_compaction(&mut self, new_estimate: u64, new_item_count: u64)`
  - `TokenLedger::reseeded_for_items(items: &[ConversationItem]) -> Self`：rewind/legacy fallback 的纯本地估算状态（authoritative=None、anchor=item count）
  - `TokenLedger::restore_against_items(&mut self, items: &[ConversationItem])`：验证 anchor；anchor 后只有 User/ToolResult/SystemReminder 等本地输入时重建 delta。若 tail 出现 Assistant/Reasoning/BackendToolCall，说明 sidecar 已跨过一次未记录 usage 的 provider 响应，旧权威基线失效并改用完整本地估算；anchor 越界同样清除 authoritative_total
  - `usage::estimate_items_tokens(&[ConversationItem]) -> u64`（bytes/4）
  - `ChatStateHandle::record_usage(&self, usage: Option<TokenUsage>)`、`usage_snapshot(&self) -> TokenLedger`、`reseed_after_compaction(&self, items: &[ConversationItem])`、`reseed_usage_for_rewind(&self, items: &[ConversationItem])`。禁止单一 `reseed_usage` 同时服务 compact 与 rewind：compact 必须走 `reseed_after_compaction`（按比例保留 Complete 基线），rewind 必须走 `reseeded_for_items`（authoritative=None）。None usage 按 Missing 处理并清除旧权威基线
  - `ChatRequest { request: ConversationRequest, ledger: TokenLedger }`（`build_request(tools, provider_scope)` 返回类型；model 取 scope.model，避免两者漂移）
  - `SessionMeta { schema_version: u32, next_prompt_index: u64, jsonl_item_count: u64, usage: TokenLedger }` + `meta_path_for(&Path) -> PathBuf`（`<session>.jsonl.meta.json`）、严格 `read_meta`/`write_meta_atomic`。写入时 `schema_version = persist::SCHEMA_VERSION`，不要依赖 `Default`
  - meta 是可校验缓存而不是唯一事实来源：load 必须以 JSONL item count 为准；损坏、stale 或 future schema 均记录诊断后安全重算

- [ ] **Step 1: 写 usage.rs 失败测试**

```rust
#[test]
fn record_usage_resets_delta_and_sets_authoritative() {
    let mut ledger = TokenLedger::default();
    ledger.estimated_since_model = 500;
    ledger.record_usage(
        &TokenUsage {
            total_tokens: Some(10_000),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        },
        9_000,
        12,
    );
    assert_eq!(ledger.authoritative_total, Some(10_000));
    assert_eq!(ledger.estimated_since_model, 0);
    assert_eq!(ledger.estimate_at_last_response, 9_000);
    assert_eq!(ledger.last_usage_completeness, UsageCompleteness::Complete);
    assert_eq!(ledger.usage_anchor_item_count, 12);
}

#[test]
fn missing_usage_keeps_pure_estimation() {
    let ledger = TokenLedger::default();
    assert_eq!(ledger.effective_input_tokens(1_234), 1_234);
}

#[test]
fn effective_total_is_authoritative_plus_delta() {
    let mut ledger = TokenLedger::default();
    ledger.record_usage(
        &TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        },
        100,
        2,
    );
    ledger.estimated_since_model = 30;
    assert_eq!(ledger.effective_input_tokens(999_999), 150); // 120 + 30
}

#[test]
fn reseed_after_compaction_uses_ratio_capped_at_pre_total() {
    let mut ledger = TokenLedger::default();
    ledger.record_usage(
        &TokenUsage {
            total_tokens: Some(10_000),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        },
        5_000,
        8,
    );
    ledger.reseed_after_compaction(1_000, 3); // ratio 0.2 -> 2_000
    assert_eq!(ledger.authoritative_total, Some(2_000));
    assert_eq!(ledger.estimate_at_last_response, 1_000);
    assert_eq!(ledger.estimated_since_model, 0);
}

#[test]
fn partial_usage_clears_authoritative_and_uses_full_estimate() {
    let mut ledger = TokenLedger::default();
    ledger.authoritative_total = Some(999);
    ledger.record_usage(
        &TokenUsage {
            input_tokens: Some(10),
            completeness: UsageCompleteness::Partial,
            ..Default::default()
        },
        8,
        3,
    );
    assert_eq!(ledger.last_usage_completeness, UsageCompleteness::Partial);
    assert_eq!(ledger.authoritative_total, None);
    assert_eq!(ledger.effective_input_tokens(123), 123);
}

#[test]
fn stale_sidecar_rebuilds_delta_from_jsonl_anchor() {
    let mut ledger = TokenLedger::default();
    ledger.record_usage(
        &TokenUsage {
            total_tokens: Some(1_000),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        },
        800,
        2,
    );
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("u"),
        ConversationItem::tool_result("c", "x".repeat(400)),
    ];
    ledger.restore_against_items(&items);
    assert_eq!(ledger.authoritative_total, Some(1_000));
    assert!(ledger.estimated_since_model >= 100);
}

#[test]
fn stale_sidecar_across_provider_response_clears_authoritative() {
    let mut ledger = TokenLedger::default();
    ledger.record_usage(
        &TokenUsage {
            total_tokens: Some(1_000),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        },
        800,
        2,
    );
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("u"),
        ConversationItem::assistant("new", vec![]),
    ];
    ledger.restore_against_items(&items);
    assert_eq!(ledger.authoritative_total, None);
    assert_eq!(ledger.effective_input_tokens(321), 321);
}

#[test]
fn invalid_anchor_falls_back_to_full_estimate() {
    let mut ledger = TokenLedger::default();
    ledger.authoritative_total = Some(9_999);
    ledger.usage_anchor_item_count = 8;
    ledger.restore_against_items(&[ConversationItem::user("only")]);
    assert_eq!(ledger.authoritative_total, None);
    assert_eq!(ledger.effective_input_tokens(50), 50);
}

#[test]
fn missing_usage_after_complete_response_clears_old_authoritative_baseline() {
    let mut ledger = TokenLedger::default();
    ledger.record_usage(
        &TokenUsage {
            total_tokens: Some(1_000),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        },
        800,
        2,
    );
    ledger.record_usage(&TokenUsage::default(), 900, 3);
    assert_eq!(ledger.authoritative_total, None);
    assert_eq!(ledger.effective_input_tokens(900), 900);
}

#[test]
fn compact_reseed_keeps_scaled_complete_baseline() {
    let mut ledger = TokenLedger::default();
    ledger.record_usage(
        &TokenUsage {
            total_tokens: Some(10_000),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        },
        5_000,
        8,
    );
    ledger.reseed_after_compaction(1_000, 3);
    assert_eq!(ledger.authoritative_total, Some(2_000));
}

#[test]
fn reseeded_for_items_clears_authoritative_baseline() {
    let mut ledger = TokenLedger::default();
    ledger.record_usage(
        &TokenUsage {
            total_tokens: Some(10_000),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        },
        5_000,
        4,
    );
    let items = vec![ConversationItem::user("keep")];
    let rewound = TokenLedger::reseeded_for_items(&items);
    assert_eq!(rewound.authoritative_total, None);
    assert_eq!(rewound.last_usage_completeness, UsageCompleteness::Missing);
    assert_eq!(rewound.usage_anchor_item_count, 1);
}
```

- [ ] **Step 2: 运行确认失败后实现 usage.rs**

Run: `cargo test -p nanobuild-chat usage`（Expected: 编译失败）

```rust
// crates/nanobuild-chat/src/usage.rs
use nanobuild_types::{ConversationItem, TokenUsage, UsageCompleteness};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenLedger {
    pub authoritative_total: Option<u64>,
    pub estimate_at_last_response: u64,
    pub estimated_since_model: u64,
    pub last_usage_completeness: UsageCompleteness,
    pub usage_anchor_item_count: u64,
}

impl TokenLedger {
    /// completeness 由 provider adapter 给出；chat state 不从 0/缺字段猜测。
    pub fn record_usage(
        &mut self,
        usage: &TokenUsage,
        current_estimate: u64,
        current_item_count: u64,
    ) {
        self.last_usage_completeness = usage.completeness;
        self.authoritative_total = usage.authoritative_context_total();
        self.estimate_at_last_response = current_estimate;
        self.estimated_since_model = 0;
        self.usage_anchor_item_count = current_item_count;
    }

    pub fn effective_input_tokens(&self, full_estimate: u64) -> u64 {
        match self.authoritative_total {
            Some(total) => total.saturating_add(self.estimated_since_model),
            None => full_estimate,
        }
    }

    /// 压缩后按 new_estimate × total ÷ base 比例重播种，上限为压缩前 total。
    pub fn reseed_after_compaction(&mut self, new_estimate: u64, new_item_count: u64) {
        if let Some(total) = self.authoritative_total {
            let base = self.estimate_at_last_response;
            let reseeded = if base == 0 {
                new_estimate
            } else {
                (new_estimate as u128 * total as u128 / base as u128) as u64
            };
            self.authoritative_total = Some(reseeded.min(total));
        }
        self.estimate_at_last_response = new_estimate;
        self.estimated_since_model = 0;
        self.usage_anchor_item_count = new_item_count;
    }

    /// rewind：丢弃权威基线，按当前 items 纯估算。不得与 compact 共用。
    pub fn reseeded_for_items(items: &[ConversationItem]) -> Self {
        Self {
            authoritative_total: None,
            estimate_at_last_response: estimate_items_tokens(items),
            estimated_since_model: 0,
            last_usage_completeness: UsageCompleteness::Missing,
            usage_anchor_item_count: items.len() as u64,
        }
    }

    pub fn restore_against_items(&mut self, items: &[ConversationItem]) {
        let Ok(anchor) = usize::try_from(self.usage_anchor_item_count) else {
            self.clear_authoritative();
            return;
        };
        if self.authoritative_total.is_none() || anchor > items.len() {
            self.clear_authoritative();
            return;
        }
        let tail = &items[anchor..];
        if tail.iter().any(is_provider_output_item) {
            self.clear_authoritative();
            return;
        }
        self.estimated_since_model = estimate_delta_items(tail);
    }

    fn clear_authoritative(&mut self) {
        self.authoritative_total = None;
        self.estimated_since_model = 0;
        self.last_usage_completeness = UsageCompleteness::Missing;
        self.usage_anchor_item_count = 0;
    }
}

pub fn estimate_items_tokens(items: &[ConversationItem]) -> u64 {
    let mut bytes = 0usize;
    for item in items {
        match item {
            ConversationItem::System(i) => bytes += i.content.len(),
            ConversationItem::User(i) => bytes += i.content.len() + i.images.len() * 1_200,
            ConversationItem::Assistant(i) => {
                bytes += i.content.len();
                for call in &i.tool_calls {
                    bytes += call.name.len() + call.arguments.len();
                }
            }
            ConversationItem::ToolResult(i) => bytes += i.content.len(),
            ConversationItem::SystemReminder(i) => bytes += i.content.len(),
            ConversationItem::Reasoning(i) => {
                if let Some(raw) = &i.raw {
                    bytes += raw.byte_len();
                } else {
                    bytes += i.text.as_deref().map(str::len).unwrap_or(0);
                    bytes += i.encrypted.as_deref().map(str::len).unwrap_or(0);
                }
            }
            ConversationItem::BackendToolCall(i) => {
                bytes += i.raw.byte_len();
            }
        }
    }
    ((bytes + 3) / 4) as u64
}

fn estimate_delta_items(items: &[ConversationItem]) -> u64 {
    items.iter()
        .map(|item| estimate_items_tokens(std::slice::from_ref(item)))
        .fold(0u64, u64::saturating_add)
}

fn is_provider_output_item(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::Assistant(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
    )
}
```

`lib.rs` 增加 `pub mod usage; pub use usage::{estimate_items_tokens, TokenLedger};`；`UsageCompleteness` 从 nanobuild-types re-export，不在 chat crate 重复定义。

`persist.rs` 本 Task 就加入：

```rust
pub(crate) const SCHEMA_VERSION: u32 = 2;
```

`SessionMeta` 写入必须用该常量。JSONL header 仍等到 Task 6 才写，但 meta 不得用 `Default` 的 0。

- [ ] **Step 3: 运行 usage 测试通过**

Run: `cargo test -p nanobuild-chat usage`
Expected: PASS。

- [ ] **Step 4: actor/handle 接线（失败测试先行）**

在 `crates/nanobuild-chat/src/handle.rs` tests 追加：

```rust
#[tokio::test]
async fn ledger_records_usage_and_counts_non_assistant_pushes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into()).await.unwrap();
    chat.push_user_message("hello world".into()).await.unwrap(); // 增加 delta
    chat.record_usage(Some(TokenUsage {
        total_tokens: Some(1_000),
        completeness: UsageCompleteness::Complete,
        ..Default::default()
    })).await.unwrap();
    let ledger = chat.usage_snapshot().await.unwrap();
    assert_eq!(ledger.authoritative_total, Some(1_000));
    assert_eq!(ledger.estimated_since_model, 0);
    chat.push_tool_result(ToolResultItem { tool_call_id: "c".into(), content: "x".repeat(400) }).await.unwrap();
    let ledger = chat.usage_snapshot().await.unwrap();
    assert!(ledger.estimated_since_model >= 100); // 400 bytes / 4
    // meta sidecar 已写出且可恢复
    let meta = crate::usage::read_meta(&crate::usage::meta_path_for(&path)).unwrap().unwrap();
    assert_eq!(meta.usage.authoritative_total, Some(1_000));
}
```

实现：
- `commands.rs`：`ChatCommand` 增加 `RecordUsage { usage: TokenUsage, reply: oneshot::Sender<ChatResult<()>> }`（**不是 Option**；handle 把 `None` 转成 `TokenUsage::default()` 再发送）、`UsageSnapshot { reply: oneshot::Sender<ChatResult<TokenLedger>> }`、`ReseedAfterCompaction { items: Vec<ConversationItem>, reply: oneshot::Sender<ChatResult<()>> }`、`ReseedForRewind { items: Vec<ConversationItem>, reply: oneshot::Sender<ChatResult<()>> }`。两个 reseed 命令不得共用实现。
- `actor.rs`：`run` 增加验证后的 `TokenLedger`、`next_prompt_index` 与路径信息。`Push` 分支：push 成功后，仅 User/ToolResult/SystemReminder/System 等非 provider-output item 更新内存 delta；Assistant/Reasoning/BackendToolCall 在紧随其后的 `RecordUsage` 建立新 anchor，若流程在此之前崩溃，resume 会因 anchor tail 含 provider output 清除旧权威基线。无需每次 push 都写 sidecar。`RecordUsage`：收到的已是 `TokenUsage`（handle 已把 None 转 default/Missing）。取得 `current_item_count = items.len()`，调用 `ledger.record_usage(&usage, estimate_items_tokens(&items), current_item_count)`；File 模式以当前 `jsonl_item_count` 写 meta。`record_usage` 对 Partial 也会写 `usage_anchor_item_count`，但 `authoritative_total=None`，`restore_against_items` 会走 clear；不要据此认为 Partial 建立了权威基线。meta 写失败不能让会话立即失败，但必须使 ledger 标记 dirty 并记录错误；下一次成功写入覆盖，resume 仍由 JSONL anchor 校验保护。`UsageSnapshot` 返回 clone。`ReseedAfterCompaction`：`ledger.reseed_after_compaction(estimate_items_tokens(&items), items.len() as u64)` 并写 meta（`schema_version = persist::SCHEMA_VERSION`）。`ReseedForRewind`：`*ledger = TokenLedger::reseeded_for_items(&items)` 并写 meta。
- 增加 `ReservePromptIndex` command：actor 在返回 index 前递增 `next_prompt_index` 并原子写 meta；写失败则不开始 prompt。这样即使 prompt 没有文件变化或进程随后崩溃，index 也不会在 resume 后复用。
- `handle.rs`：四个新公开方法 `record_usage` / `usage_snapshot` / `reseed_after_compaction` / `reseed_usage_for_rewind`（模式与 `replace_items` 相同）；`build_request` 改为返回 `ChatResult<ChatRequest>`，其中

```rust
#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub request: ConversationRequest,
    pub ledger: TokenLedger,
}
```

actor 的 `repair_and_build` 同步返回 `ChatRequest { request, ledger: ledger.clone() }`。
- `usage.rs` 追加：

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub schema_version: u32, // 写入 persist::SCHEMA_VERSION；Deserialize 缺省不得当成受支持版本
    #[serde(default)]
    pub next_prompt_index: u64,
    #[serde(default)]
    pub jsonl_item_count: u64,
    #[serde(default)]
    pub usage: TokenLedger,
}
pub fn meta_path_for(session: &std::path::Path) -> std::path::PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".meta.json");
    session.with_file_name(name)
}
pub fn read_meta(path: &std::path::Path) -> std::io::Result<Option<SessionMeta>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = serde_json::from_str(&raw).map_err(std::io::Error::other)?;
    Ok(Some(meta))
}
pub fn write_meta_atomic(path: &std::path::Path, meta: &SessionMeta) -> std::io::Result<()> {
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
    // `s.jsonl.meta.json`.with_extension("meta.tmp") 会变成 `s.jsonl.meta.meta.tmp`。
    // 与 persist.rs rewrite 一样：同目录、file_name + ".tmp"，再 rename。
    let tmp = {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".tmp");
        path.with_file_name(name)
    };
    let bytes = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    // 与 JSONL 一致性依赖 item-count 校验；平台支持时同步 parent dir。
    Ok(())
}
```

- `ChatStateHandle::load`：先加载 JSONL items，再读 sidecar。只有 `schema_version` 受支持、`meta.jsonl_item_count <= items.len()`、`usage_anchor_item_count <= items.len()` 时接受 ledger，并调用 `restore_against_items` 重建 anchor 后增量；sidecar 缺失/损坏/future schema/anchor 越界时 `TokenLedger::default()` + 明确诊断，auto-compact 使用完整本地估算。`meta.jsonl_item_count < items.len()` 是可恢复的 stale sidecar，不得直接信任旧 delta。经新增内部通道把验证后的 ledger 与 `next_prompt_index` 注入 actor。

- [ ] **Step 5: 修复所有 build_request 调用方并运行**

`TurnCtx.provider_scope` 已由 Task 3 的 `SessionWiring` 注入（与 sampler accumulator 同源）。`crates/nanobuild-shell/src/session/turn.rs` :97-102 改为：

```rust
let chat_request = match ctx.chat.build_request(tools, ctx.provider_scope.clone()).await {
    Ok(chat_request) => chat_request,
    Err(error) => return persistence_outcome(&ctx.events, error),
};
let req = chat_request.request;
let token_estimate = estimate_request_token_budget(&req);
let estimated_input_tokens = chat_request.ledger.effective_input_tokens(token_estimate.input_tokens());
```

其余 `build_request` 调用方（若还有）同步改为 `.request`。summarizer 输入**不是** `build_request`：`session/compact.rs:39-46` 直接构造 `ConversationRequest`，必须在 Task 3 已补 `provider_scope`。

Run: `cargo test -p nanobuild-chat -p nanobuild-shell`
Expected: PASS。

- [ ] **Step 6: turn 完成后 record_usage + compact reseed（失败测试先行）**

shell 测试追加：scripted 两轮响应，第一轮 `ConversationResponse.usage = Some(TokenUsage { total_tokens: Some(5_000), completeness: UsageCompleteness::Complete, .. })`；turn 结束后 `chat.usage_snapshot().authoritative_total == Some(5_000)`。另以 Partial/Missing/全 0 三组 fixture 断言 `authoritative_total == None` 且下一轮 auto-compact 使用 full estimate。

实现：`turn.rs` 在 response.items 全部持久化之后、任何 `execute_tool_calls` 之前记录 usage；无 tool-call 的返回分支也必须经过同一 helper。这样随后追加的 ToolResult 会落入 anchor 后 delta，而不会被本轮 `record_usage` 再次清零：

```rust
if let Err(error) = ctx.chat.record_usage(response.usage.clone()).await {
    return persistence_outcome(&ctx.events, error);
}
```

`handle.record_usage` 接收 `Option<TokenUsage>`，None 转为 `TokenUsage::default()` 后再发 `ChatCommand::RecordUsage { usage: TokenUsage, ... }`。不能在 usage 缺失时保留上一轮 authoritative_total，否则下一轮会把旧 provider 基线误当成最近响应后的上下文。适配器必须把全 0 标 `Missing`：`authoritative_context_total()` 对 Complete 且 total=0 返回 None，但 `last_usage_completeness` 仍可能是 Complete。

`crates/nanobuild-shell/src/session/compact.rs` 的 `compact_chat` 在 `replace_items` 成功后走 **`reseed_after_compaction`**，不得调用 rewind 用的 `reseeded_for_items`（那会清掉 Complete 基线）：

```rust
let new_items = ctx.chat.items().await?;
ctx.chat.reseed_after_compaction(&new_items).await?;
```

加测试：Complete usage 后再 compact，`usage_snapshot().authoritative_total` 仍是 Some（按比例缩小），不是 None。

- [ ] **Step 7: resume 恢复 ledger 测试 + 全量运行**

测试矩阵：

1. spawn → record Complete usage → drop；load 后 authoritative_total 恢复；
2. record usage 后再 append ToolResult、不再写 meta、模拟崩溃；load 后用 anchor 后 JSONL tail 重建 delta；
3. sidecar 落后且 tail 含 Assistant/Reasoning/BackendToolCall → 清除 authoritative 并用 full estimate；
4. sidecar `jsonl_item_count`/anchor 大于实际 JSONL（回滚、手工截断）→ 清除 authoritative 并用 full estimate；
5. sidecar 损坏/future schema/删除 → Missing + full estimate；
6. reserve prompt index 后无文件编辑直接退出；load 后 next index 仍单调递增。

Run: `cargo test --workspace`
Expected: PASS。

- [ ] **Step 8: Commit**

```bash
git add crates/nanobuild-chat crates/nanobuild-shell
git diff --cached --check
git commit -m "feat: calibrate token accounting with provider-reported usage"
```

---

### Task 5: hard-deny 权限规则引擎 + workspace 写边界

**Files:**
- Create: `crates/nanobuild-tools/src/rules.rs`
- Modify: `crates/nanobuild-tools/src/{paths,permission,preview,lib,tool}.rs`、`Cargo.toml`
- Modify: `crates/nanobuild-tools/src/implementations/{read_file,grep,list_dir,write_file,search_replace}.rs`（`run()` 调用 guard；不改这些文件则默认 deny/边界对真实 I/O 无效）
- Note: `delete_file` 的 access/mutation 名称可在本 Task 的通用 helper 中预留，但实现与注册延后到 Task 7，与 snapshot observer 同一提交，禁止出现“已可删除但尚不可 rewind”的中间 commit
- Modify: 根 `Cargo.toml`（workspace deps 增加 `globset = "0.4"`，**不要**加 `glob`）
- Modify: `crates/nanobuild-shell/src/session/{mod,tool_calls}.rs`、`crates/nanobuild-shell/src/host.rs`
- Modify: `crates/nanobuild/src/{config,lib,session_ui}.rs`（装配函数、`new_session_with_max_turns` 传入 wiring、`/clear` 不得掉回 Default）
- Modify: `crates/nanobuild/tests/cli_config.rs`（空配置经 host 锁默认）
- Modify: `README.md`、`README.zh-CN.md`（**改掉**「绝对路径原样使用。没有沙箱。」；delete_file 文档延后到 Task 9）
- Test: `rules.rs` tests、`implementations` 的 grep/list/write guard 测试、shell tool_calls 集成测试、cli_config 生产默认测试

**Interfaces:**
- Produces:
  - `RuleAction { Allow, Deny, Ask }`（serde lowercase，Default=Deny）。TOML 只写 `tool = "read"` 且缺 pattern = 拒绝全部 read；README 必须写明
  - `RuleTool { Any, Bash, Edit, Read }`（serde lowercase）
  - `PermissionRule { action: RuleAction, tool: RuleTool, pattern: Option<String> }`
  - `ToolAccess { Bash(String), Edit(PathBuf), Read(Option<PathBuf>) }`
  - `PolicyVerdict { Allow, Deny(String), Ask(String) }`
  - `PermissionPolicy::compile(rules: &[PermissionRule]) -> Result<Self, PolicyCompileError>`；任何无效 deny/ask/allow pattern 都让配置加载失败，不告警后跳过
  - `evaluate(&self, access: &ToolAccess, cwd: &Path) -> Option<PolicyVerdict>`
  - `ReadGuardPhase { Preview, Execute(ApprovedAccessSet) }` 与 `ReadPathGuard::blocks_read(&self, path: &Path, phase: &ReadGuardPhase) -> bool`：Deny 在所有 phase 都返回 true；Ask 在 Preview/同步枚举中返回 true，在 Execute 中要求该路径命中的**每个 Ask rule index**都在 set 内获得授权。带 pattern 的批准绑定 canonical exact path，不按目录前缀扩散；缺 pattern 的 Ask 可绑定当前 call-wide。grep/list 发现的新 child-specific Ask 仍跳过
  - `ApprovedAccessSet` 由 shell 在 PermissionDecision::Allow 或 bypass 后针对预检阶段实际命中的 Ask rule 构造，元素为 `{ rule_index, tool_call_id, tool, scope: Exact(PathBuf) | CallWide }`；不能跨 tool call/grant/session 复用，不能包含 Deny。CallWide 只允许由 `pattern=None` 的 Ask 产生
  - `BashEnforcement { Unrestricted, RequireSandbox }`。**默认 Unrestricted。** 仅当用户显式 `bash_requires_sandbox = true` 时为 RequireSandbox；不得因为存在 path deny 或 workspace boundary 就自动切换
  - `SessionPolicy { policy: PermissionPolicy, writable_roots: Vec<PathBuf>, enforce_workspace_boundary: bool, bash_enforcement: BashEnforcement, sandbox_available: bool }`。`Default` / `SessionWiring::new` 与生产空配置在 **bash** 这一点上相同（Unrestricted）。生产默认敏感 deny 与 write boundary 只存在于 `session_policy_from_app_config`
  - `nanobuild::session_policy_from_app_config(cfg: &AppConfig, cwd: &Path) -> Result<SessionPolicy, ConfigError>`：自由函数，放在 `crates/nanobuild/src/config.rs`。**不是** `SessionPolicy` 的 inherent 方法
  - `accesses_for` / `within_write_boundary` 同前；`search_replace` 同时产生 Read + Edit access，确保自定义 Read Ask 不会只在执行 guard 才出现且永远得不到批准；`delete_file` 产生 Edit access
  - `ReadPathGuard` / `WritePathGuard` 与 `ReadGuardPhase` 注入 `ToolContext`（`tool.rs`）。preview context 固定 `Preview`；实际执行 context 使用本次 call 的 `Execute(ApprovedAccessSet)`；测试 default None = 无 policy
  - `paths::normalize_path` 改为 `pub`（从 `permission.rs:75` 移入）

- [ ] **Step 1: 写规则引擎失败测试**

在 `rules.rs`（新建，先写 tests 模块 + 最小 stub 使编译通过再迭代）：

```rust
#[test]
fn deny_beats_allow_regardless_of_rule_order() {
    let policy = PermissionPolicy::compile(&[
        PermissionRule { action: RuleAction::Allow, tool: RuleTool::Edit, pattern: Some("**/*.rs".into()) },
        PermissionRule { action: RuleAction::Deny, tool: RuleTool::Edit, pattern: Some("**/secret.rs".into()) },
    ]).unwrap();
    let cwd = std::env::temp_dir();
    let verdict = policy.evaluate(&ToolAccess::Edit(cwd.join("src/secret.rs")), &cwd);
    assert!(matches!(verdict, Some(PolicyVerdict::Deny(_))));
    let verdict = policy.evaluate(&ToolAccess::Edit(cwd.join("src/main.rs")), &cwd);
    assert!(matches!(verdict, Some(PolicyVerdict::Allow)));
}

#[test]
fn deny_applies_to_read_tools_too() {
    let policy = PermissionPolicy::compile(&[
        PermissionRule { action: RuleAction::Deny, tool: RuleTool::Read, pattern: Some("**/.env".into()) },
    ]).unwrap();
    let cwd = std::env::temp_dir();
    assert!(matches!(
        policy.evaluate(&ToolAccess::Read(Some(cwd.join(".env"))), &cwd),
        Some(PolicyVerdict::Deny(_))
    ));
}

#[test]
fn bash_chain_is_denied_when_any_segment_matches() {
    let policy = PermissionPolicy::compile(&[
        PermissionRule { action: RuleAction::Deny, tool: RuleTool::Bash, pattern: Some("rm *".into()) },
    ]).unwrap();
    let cwd = std::env::temp_dir();
    let verdict = policy.evaluate(&ToolAccess::Bash("echo ok && rm -rf /tmp/x".into()), &cwd);
    assert!(matches!(verdict, Some(PolicyVerdict::Deny(_))));
}

#[test]
fn undecomposable_bash_with_deny_rule_fails_closed_to_deny() {
    let policy = PermissionPolicy::compile(&[
        PermissionRule { action: RuleAction::Deny, tool: RuleTool::Bash, pattern: Some("rm *".into()) },
    ]).unwrap();
    let cwd = std::env::temp_dir();
    let verdict = policy.evaluate(&ToolAccess::Bash("$(cat /etc/passwd)".into()), &cwd);
    assert!(matches!(verdict, Some(PolicyVerdict::Deny(_))));
}

#[test]
fn undecomposable_bash_with_only_ask_rule_is_ask() {
    let policy = PermissionPolicy::compile(&[
        PermissionRule { action: RuleAction::Ask, tool: RuleTool::Bash, pattern: Some("rm *".into()) },
    ]).unwrap();
    let cwd = std::env::temp_dir();
    let verdict = policy.evaluate(&ToolAccess::Bash("$(cat /etc/passwd)".into()), &cwd);
    assert!(matches!(verdict, Some(PolicyVerdict::Ask(_))));
}

#[test]
fn invalid_deny_glob_rejects_policy_compilation() {
    let result = PermissionPolicy::compile(&[
        PermissionRule { action: RuleAction::Deny, tool: RuleTool::Read, pattern: Some("[".into()) },
    ]);
    assert!(result.is_err());
}

#[test]
fn gitignore_glob_matches_nested_and_cwd_env() {
    let policy = PermissionPolicy::compile(&[
        PermissionRule { action: RuleAction::Deny, tool: RuleTool::Read, pattern: Some("**/.env".into()) },
        PermissionRule { action: RuleAction::Deny, tool: RuleTool::Read, pattern: Some("**/*.pem".into()) },
    ]).unwrap();
    let cwd = std::env::temp_dir();
    for path in [cwd.join(".env"), cwd.join("src/.env"), cwd.join("a/b/.env"), cwd.join("x.pem")] {
        assert!(
            matches!(policy.evaluate(&ToolAccess::Read(Some(path.clone())), &cwd), Some(PolicyVerdict::Deny(_))),
            "expected deny for {}",
            path.display()
        );
    }
    assert!(matches!(
        policy.evaluate(&ToolAccess::Read(Some(cwd.join("./.env"))), &cwd),
        Some(PolicyVerdict::Deny(_))
    ));
}

#[test]
fn basename_only_forms_are_not_used() {
    // 无 `/` 的 pattern 不得因「仅文件名」命中任意目录同名文件。
    let policy = PermissionPolicy::compile(&[
        PermissionRule { action: RuleAction::Deny, tool: RuleTool::Read, pattern: Some("id_rsa".into()) },
    ]).unwrap();
    let cwd = std::env::temp_dir();
    assert!(policy.evaluate(&ToolAccess::Read(Some(cwd.join("id_rsa"))), &cwd).is_some());
    assert!(
        policy.evaluate(&ToolAccess::Read(Some(cwd.join("src/id_rsa"))), &cwd).is_none(),
        "must not match nested basename-only"
    );
}

#[test]
fn default_path_policy_does_not_disable_bash() {
    let policy = PermissionPolicy::compile(&default_sensitive_rules()).unwrap();
    let session = SessionPolicy {
        policy,
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    assert!(session.bash_verdict().is_none());
    let cwd = std::env::temp_dir();
    assert!(session.policy.evaluate(&ToolAccess::Bash("echo hi".into()), &cwd).is_none());
    assert!(matches!(
        session.policy.evaluate(&ToolAccess::Read(Some(cwd.join(".env"))), &cwd),
        Some(PolicyVerdict::Deny(_))
    ));
}

#[test]
fn explicit_bash_requires_sandbox_denies_all_bash_without_sandbox() {
    let session = SessionPolicy {
        policy: PermissionPolicy::default(),
        writable_roots: vec![],
        enforce_workspace_boundary: false,
        bash_enforcement: BashEnforcement::RequireSandbox,
        sandbox_available: false,
    };
    assert!(matches!(session.bash_verdict(), Some(PolicyVerdict::Deny(_))));
}

// 以下三条放在 `implementations/{grep,list_dir,write_file,search_replace}.rs` 的 tests
// 或 `crates/nanobuild-tools/tests/policy_guards.rs`，不要留在 rules.rs。
#[tokio::test]
async fn grep_without_path_and_list_dir_do_not_leak_denied_entries() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("public.txt"), "hello public").unwrap();
    std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
    let opens = Arc::new(AtomicUsize::new(0));
    let policy = PermissionPolicy::compile(&[
        PermissionRule { action: RuleAction::Deny, tool: RuleTool::Read, pattern: Some("**/.env".into()) },
    ]).unwrap();
    let session = SessionPolicy {
        policy,
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let read_guard = ReadPathGuard::from_policy(&session, dir.path().to_path_buf());
    // 计数包装：每次即将 File::open 前询问 guard；.env 必须 0 次 open。
    let grep = GrepTool;
    let ctx = ToolContext {
        cwd: dir.path().to_path_buf(),
        cancel: CancellationToken::new(),
        output: None,
        read_guard: Some(read_guard.clone()),
        read_phase: ReadGuardPhase::Preview,
        write_guard: None,
    };
    let result = grep.run(&ctx, GrepArgs { pattern: "SECRET|hello".into(), path: None, glob: None }).await;
    assert!(!result.prompt_text.contains("SECRET"));
    assert!(!result.prompt_text.contains(".env"));
    assert!(result.prompt_text.contains("public") || result.ok);
    let _ = opens;
    let list = ListDirTool;
    let listed = list.run(&ctx, ListDirArgs { target_directory: ".".into() }).await;
    assert!(!listed.prompt_text.contains(".env"));
}

#[tokio::test]
async fn read_file_and_search_replace_run_honor_read_guard() {
    // .env Deny：read_file / search_replace::run 的 File::open / read_to_string 次数为 0，返回 permission denied。
}

#[tokio::test]
async fn approved_ask_allows_exact_read_but_not_unapproved_children() {
    // read_file(secret.txt) 命中 Ask：Preview 阶段 0 次 open；PermissionDecision::Allow 后，
    // Execute token 绑定本 call + canonical secret.txt，真实 run 可读取一次。
    // 同 token 不能读取 sibling.txt，也不能让 list_dir/grep 枚举到另一个 Ask child。
}

#[tokio::test]
async fn bypass_approves_ask_for_exact_access_but_never_deny() {
    // bypass 下 Ask 不弹窗且 exact read 成功；相同路径改成 Deny 后仍 0 次 open。
}

#[tokio::test]
async fn patternless_read_ask_is_call_wide_but_child_rule_is_still_enforced() {
    // grep path=None 命中 pattern=None Ask 并提示一次；Allow 后该 rule 的 CallWide token 可读取普通 child。
    // 若 secret child 另命中另一条 pattern Ask/Deny，因对应 rule index 未批准/为 Deny仍跳过。
}

#[tokio::test]
async fn write_file_calls_write_guard_before_create_dir_all() {
    // cwd 外目标：create_dir_all 不得在边界外创建父目录；guard 失败后路径不存在。
}

#[test]
fn write_boundary_contains_cwd_and_extra_roots() {
    let cwd = std::env::temp_dir();
    assert!(within_write_boundary(&cwd.join("a/b.rs"), &cwd, &[]));
    assert!(!within_write_boundary(std::path::Path::new("/etc/passwd"), &cwd, &[]));
    assert!(within_write_boundary(
        std::path::Path::new("/etc/hosts"),
        &cwd,
        &[std::path::PathBuf::from("/etc")],
    ));
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p nanobuild-tools rules`
Expected: 编译失败。

- [ ] **Step 3: 实现 rules.rs**

根 `Cargo.toml` `[workspace.dependencies]` 加 `globset = "0.4"`；`crates/nanobuild-tools/Cargo.toml` 加 `globset.workspace = true`。**不要**依赖 rust-lang `glob` crate：`**` 不是 gitignore 语义，`**/.env` 匹配不了 cwd `.env`。

`paths.rs`：`normalize_path` 从 `permission.rs:75` 移入并改 `pub fn normalize_path(path: PathBuf) -> PathBuf`（permission.rs 改为 `use crate::paths::normalize_path;`）。

`rules.rs` 核心：path pattern 用 `globset::GlobBuilder::new(pattern).literal_separator(true).build()?.compile_matcher()` 一次编译并在错误中保留 rule index。compile 时若 pattern 以 `**/` 开头，**额外**加入去掉该前缀的 matcher（`**/.env` → `.env`），以便相对 `.env` 命中；不要用 basename-only 去匹配任意目录。command pattern 用 `literal_separator(false)`（否则 `rm *` 无法覆盖带 `/tmp/x` 的参数）。匹配路径时对以下 forms 任一命中即命中（对齐 Grok `path_match_forms`，`policy.rs:779-801`）：规范化绝对路径、cwd 相对、`./` 相对。**不要**加入「仅文件名」。`**/.env` 必须匹配 cwd `.env`。

```rust
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use crate::paths::{normalize_path, resolve_path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    #[default]
    Deny,
    Allow,
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleTool { Any, Bash, Edit, Read }

#[derive(Debug, Clone, Deserialize)]
pub struct PermissionRule {
    #[serde(default)]
    pub action: RuleAction,
    pub tool: RuleTool,
    pub pattern: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ToolAccess { Bash(String), Edit(PathBuf), Read(Option<PathBuf>) }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyVerdict { Allow, Deny(String), Ask(String) }

pub struct PolicyEvaluation {
    pub verdict: Option<PolicyVerdict>,
    pub ask_matches: Vec<AskMatch>, // rule index + Exact(canonical path) 或 pattern=None 的 CallWide
}

struct CompiledRule {
    action: RuleAction,
    tool: RuleTool,
    pattern: Option<globset::GlobMatcher>,
    raw_pattern: Option<String>,
}

#[derive(Default, Clone)]
pub struct PermissionPolicy { rules: Arc<Vec<CompiledRule>> }

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BashEnforcement {
    #[default]
    Unrestricted,
    RequireSandbox,
}

#[derive(Clone, Default)]
pub struct SessionPolicy {
    pub policy: PermissionPolicy,
    pub writable_roots: Vec<PathBuf>,
    pub enforce_workspace_boundary: bool,
    pub bash_enforcement: BashEnforcement,
    pub sandbox_available: bool,
}

impl PermissionPolicy {
    pub fn compile(rules: &[PermissionRule]) -> Result<Self, PolicyCompileError> {
        /* globset::GlobBuilder；任一 pattern 失败立即返回带 rule index/raw pattern 的错误 */
    }

    pub fn has_bash_deny_rules(&self) -> bool {
        self.rules.iter().any(|r| {
            matches!(r.action, RuleAction::Deny) && matches!(r.tool, RuleTool::Bash | RuleTool::Any)
        })
    }
    pub fn has_bash_ask_rules(&self) -> bool {
        self.rules.iter().any(|r| {
            matches!(r.action, RuleAction::Ask) && matches!(r.tool, RuleTool::Bash | RuleTool::Any)
        })
    }

    pub fn evaluate(&self, access: &ToolAccess, cwd: &Path) -> Option<PolicyVerdict> {
        match access {
            ToolAccess::Bash(command) => self.evaluate_bash(command, cwd),
            ToolAccess::Edit(path) => self.evaluate_path(path, cwd, RuleTool::Edit),
            ToolAccess::Read(path) => match path {
                Some(path) => self.evaluate_path(path, cwd, RuleTool::Read),
                // grep 未给 path：仍匹配 tool=read|any 且 pattern=None 的规则；带 path
                // pattern 留给逐 child guard 判定，避免在尚无实际路径时伪造 match。
                None => self.evaluate_pathless(RuleTool::Read),
            },
        }
    }
    pub fn evaluate_all(&self, accesses: &[ToolAccess], cwd: &Path) -> PolicyEvaluation {
        // 跨所有 access 统一做 Deny > Ask > Allow；search_replace 的 Read/Edit 不能各自覆盖。
        // 返回的 ask_matches 只供当前 call 在最终 Allow/bypass 后生成 rule-bound approval token。
    }
    // evaluate_path：同时取得请求路径与 canonicalize_nearest_existing 后的实际目标；
    // globset matcher（literal_separator=true）对 canonical/相对/`./` 任一 form 命中即算命中，
    // 防止 public-link -> .env 之类 symlink alias 绕过。对每条 tool ∈ {context_tool, Any} 且 pattern 匹配
    // 的规则收集；任一 Deny → Some(Deny(reason))；否则有 Ask → Some(Ask(reason))；否则有 Allow → Some(Allow)；无匹配 → None。
    // ReadPathGuard::blocks_read：Deny 永远 true；Ask 在 Preview true，在 Execute 中要求所有
    // matched Ask rule 都有当前 call 的 Exact 或合法 CallWide approval；None/Allow false。
    // evaluate_bash：split_shell_commands；None（不可拆分）→ 存在 bash|any 的 Deny 规则则 Some(Deny("无法解析命令，fail closed"))；
    // 只有 Ask 规则则 Some(Ask)；没有任何 bash/any Restrict 规则则 None。
    // 否则逐段用 globset matcher（literal_separator=false）匹配命令字符串
    //（tool ∈ {Bash, Any}）：任一段 Deny → Deny；任一段 Ask → Ask；
    // 否则任一 Allow → Allow；完全无匹配 → None。
    // 仅当用户显式 RequireSandbox 且无 sandbox 时，更外层 bash_verdict 先拒绝全部 bash。
    // 默认 Unrestricted：path deny / write boundary 不调用 bash_verdict。
}

impl SessionPolicy {
    pub fn bash_verdict(&self) -> Option<PolicyVerdict> {
        if self.bash_enforcement == BashEnforcement::RequireSandbox && !self.sandbox_available {
            Some(PolicyVerdict::Deny(
                "bash disabled: bash_requires_sandbox is set and no OS sandbox is available".into(),
            ))
        } else {
            None
        }
    }
}

pub fn split_shell_commands(command: &str) -> Option<Vec<String>> {
    // 状态机：单双引号内不分割；反斜杠转义下一字符；遇到未配对引号、`$(`、反引号 → None；
    // 在 ; && || | & 换行处切段；每段 trim，空段丢弃。
}

pub fn accesses_for(cwd: &Path, tool: &str, args: &serde_json::Value) -> Vec<ToolAccess> {
    match tool {
        "write_file" | "delete_file" => args.get("path").and_then(|v| v.as_str())
            .map(|p| vec![ToolAccess::Edit(resolve_path(cwd, p))]).unwrap_or_default(),
        "search_replace" => args.get("file_path").and_then(|v| v.as_str()).map(|p| {
            let path = resolve_path(cwd, p);
            vec![ToolAccess::Read(Some(path.clone())), ToolAccess::Edit(path)]
        }).unwrap_or_default(),
        "bash" => args.get("command").and_then(|v| v.as_str())
            .map(|c| vec![ToolAccess::Bash(c.to_string())]).unwrap_or_default(),
        // await_bash 只有 task_id，不启动新命令；沿用原 bash task 的已记录 policy/scope。
        "await_bash" => vec![],
        "read_file" => args.get("target_file").and_then(|v| v.as_str())
            .map(|p| vec![ToolAccess::Read(Some(resolve_path(cwd, p)))]).unwrap_or_default(),
        "list_dir" => args.get("target_directory").and_then(|v| v.as_str())
            .map(|p| vec![ToolAccess::Read(Some(resolve_path(cwd, p)))]).unwrap_or_default(),
        "grep" => vec![ToolAccess::Read(args.get("path").and_then(|v| v.as_str()).map(|p| resolve_path(cwd, p)))],
        _ => vec![],
    }
}

pub fn within_write_boundary(path: &Path, cwd: &Path, writable_roots: &[PathBuf]) -> bool {
    let Ok(target) = canonicalize_nearest_existing(path) else { return false };
    std::iter::once(cwd).chain(writable_roots.iter().map(PathBuf::as_path)).any(|root| {
        canonicalize_nearest_existing(root)
            .is_ok_and(|canonical_root| target.starts_with(canonical_root))
    })
}

pub fn default_sensitive_rules() -> Vec<PermissionRule> {
    // read+edit deny：**/.env、**/.env.*、**/*.pem、**/*.key、**/.ssh/**、**/.aws/**
}
```

`canonicalize_nearest_existing` 必须在 `paths.rs` 明确定义：从目标向上找到最近的已存在 ancestor，`std::fs::canonicalize` 解析该 ancestor 的 symlink，再逐段附加不存在的 suffix；任何权限/非法路径错误都 fail closed。不能只做 lexical `normalize_path`，否则 existing symlink 或 nonexistent symlink-parent 会逃出 boundary。

同时定义共享的 capability-style I/O helper：从已经批准且 canonicalize 的 workspace/writable root 打开目录 handle，逐组件解析相对路径并拒绝 symlink/reparse-point，最终返回与目标绑定的 file/parent handle。快照 read、write truncate/replace 与 delete unlink 都必须通过该 anchored handle 完成，不能在 guard 后重新按裸绝对路径 open/remove。Unix 可用逐级 `openat` + `O_NOFOLLOW`，Windows 用不跟随 reparse point 的 handle 并校验 final path；不支持安全实现的平台必须 fail closed。测试提供路径交换 hook，在 guard 后把 parent/leaf 换成 symlink，断言不会读取、写入或删除 root 外目标。

`lib.rs` re-export：`pub mod rules; pub use rules::{...}`。

`tool.rs` 的 `ToolContext` 增加：

```rust
pub struct ToolContext {
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    pub output: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    pub read_guard: Option<ReadPathGuard>,
    pub read_phase: ReadGuardPhase,
    pub write_guard: Option<WritePathGuard>,
}
```

所有测试/调用点默认 `None` + `ReadGuardPhase::Preview` 以保持无 policy 行为。preview 的 `ReadPathGuard::blocks_read` 对 Deny 和 Ask 都挡读；`read_file`/`search_replace` 的显式路径 Ask 由 tool_calls 预检提示，批准后实际执行 context 才换成 rule-bound `Execute(ApprovedAccessSet)`。list/grep 的同步 child 枚举不弹逐文件 prompt：pattern=None Ask 可在整次 call 获批，带 pattern 且未在预检中精确批准的 Ask child 始终跳过。

**必须改的 I/O 落点（现码行号）：**

- `read_file.rs:54` `File::open` 前：`if ctx.read_guard.as_ref().is_some_and(|g| g.blocks_read(&path, &ctx.read_phase)) { return permission denied; }`
- `grep.rs` `search_file`（`:151` `File::open`）第一行：同样以 `ctx.read_phase` 检查 `path`；WalkBuilder 循环里调用 `search_file` 前也可短路。省略 path 时 root=cwd，`.env` 仍必须 0 次 open；approved root 不自动批准匹配 Ask 的 child
- `list_dir.rs` `push_entry` 前：对 child 的请求路径与 canonical target 都以 phase 调 `blocks_read`；命中则跳过，不写名字、不计数被过滤数量；批准 list root 不自动批准 child
- `write_file.rs:42`：`create_dir_all(parent)` **之前** `write_guard.check(&path)?`；最终写入通过 approved root 的 anchored/no-follow parent handle 创建相邻 temp、flush 后 rename，不能裸 `fs::write(path)`
- `search_replace.rs:60` 读取前走 phase-aware `read_guard`；最终写入通过相同 anchored/no-follow helper 创建 temp + rename，不能裸 `fs::write(path)`
- Task 7 的 `delete_file.rs` 必须复用本 Task 交付的 guard/anchored helper：参数 `{ path }`，只允许删除 regular file；`write_guard.check` 与 snapshot capture 成功后，通过 anchored parent handle 对 leaf 执行 no-follow unlink。目录、symlink/reparse-point、cwd/root 本身一律拒绝；删除默认需要现有 permission prompt，`accept_edits` 可放行 Ask 但不能越过 Deny/boundary

`preview.rs` 的 `search_replace_summary` 在读取前同样走 Preview read guard。`WritePathGuard::check` 内部：nearest-existing canonical + hard deny +（若 `enforce_workspace_boundary`）`within_write_boundary`；失败返回 Err 且不得创建父目录。Task 7 注册 delete_file 时再增加 `delete_file_summary`（只展示规范化相对路径和“will delete regular file”，不读取内容），并同步 `ToolBridge::mvp`、`implementations/mod.rs`、`AgentDefinition::builtin`、`is_edit_tool` 与既有工具名测试。

TOCTOU 集成测试（shell）：`write_file` 不是 auto-allow。自定义 `PermissionHandle::request` 在返回 Allow **之前**把预检时指向 workspace 内的 symlink parent 改成 `/tmp/outside`；随后 `write_file::run` 的 use-time guard 必须 Deny，边界外文件不存在。不需要新的 fault-hook API。

- [ ] **Step 4: 运行规则引擎测试通过**

Run: `cargo test -p nanobuild-tools`
Expected: PASS。

- [ ] **Step 5: tool_calls.rs 预检接线（失败测试先行）**

在 `crates/nanobuild-shell` 新增集成测试（tests/ 或 session 模块 tests，复用 AtomicPermission::allow_all）：

```rust
#[tokio::test]
async fn policy_deny_wins_over_bypass() {
    // TurnCtx 构造带 SessionPolicy { policy: compile([deny edit **/blocked.rs]), .. }
    // permission = Arc::new(AtomicPermission::allow_all())
    // scripted 响应发起 write_file blocked.rs 调用；断言 tool result 文本以 "permission denied" 开头
    // 且文件未被创建。
}
```

实现 `session/mod.rs`：`TurnCtx` 增加 `pub policy: SessionPolicy`（从 `SessionWiring` 来）。**policy 必须在 preview 之前**。现码 `tool_calls.rs:48` 先 `preview_summary`，而 `preview.rs:48-51` 对 `search_replace` 会 `read_to_string` 整个文件。

Deny / boundary **只判定一次**，continue 后不要再 match Deny（避免两套实现打架）：

```rust
let accesses = nanobuild_tools::accesses_for(&ctx.cwd, &call.name, &args);
let enforceability = (call.name == "bash")
    .then(|| ctx.policy.bash_verdict())
    .flatten();
let evaluated = ctx.policy.policy.evaluate_all(&accesses, &ctx.cwd);
let verdict = enforceability.or(evaluated.verdict.clone());
let outside_boundary = is_edit_tool(&call.name)
    && ctx.policy.enforce_workspace_boundary
    && accesses.iter().any(|a| matches!(a, ToolAccess::Edit(p)
        if !within_write_boundary(p, &ctx.cwd, &ctx.policy.writable_roots)));
if let Some(PolicyVerdict::Deny(reason)) = &verdict {
    push_tool_result(ctx, &call.id, format!("permission denied: {reason}")).await?;
    continue;
}
if outside_boundary {
    push_tool_result(ctx, &call.id, "permission denied: path is outside configured writable roots".into()).await?;
    continue;
}
let preview_ctx = tool_ctx.with_read_phase(ReadGuardPhase::Preview);
let summary = preview_summary(&preview_ctx, &call.name, &args).await;
let grant = grant_for(&ctx.cwd, &call.name, &args);
```

`PermissionPolicy::evaluate_all` 对所有 access 做全局 `Deny > Ask > Allow` 合并，同时返回实际命中的 `AskMatch { rule_index, scope }`；Deny 时不得生成 approval。`ToolContext` 从 `ctx.policy` 注入 `read_guard`/`write_guard`：preview context 使用 `ReadGuardPhase::Preview`，只有 permission decision 最终为 Allow 后，实际 `bridge.call` context 才使用 `ReadGuardPhase::Execute(ApprovedAccessSet::for_call(&call.id, &call.name, evaluated.ask_matches))`。带 pattern 的 match 只允许本 call 的 exact canonical path；只有 pattern=None 的 rule 可生成 CallWide。Deny 与执行时新发现的未批准 child-specific Ask 永不加入。测试 default None。

预检之后只处理 Ask/Allow/auto。**Ask 不压过 `--bypass`**：bypass 时 Ask 也 auto-allow，headless `-p --bypass` 不得卡住。Deny 已在上面 continue。

```rust
let forced_ask = matches!(verdict, Some(PolicyVerdict::Ask(_))) && !ctx.permission.bypass();
let decision = match &verdict {
    Some(PolicyVerdict::Allow) => PermissionDecision::Allow,
    _ => {
        let auto = !forced_ask && (is_auto_allow(&call.name)
            || ctx.permission.bypass()
            || (ctx.permission.accept_edits() && is_edit_tool(&call.name))
            || grant.as_ref().is_some_and(|g| ctx.permission.is_granted(g)));
        if auto {
            PermissionDecision::Allow
        } else {
            tokio::select! {
                _ = cancel.cancelled() => PermissionDecision::Cancelled,
                decision = ctx.permission.request(&call.name, &summary, grant) => decision,
            }
        }
    }
};
```

进入 `PermissionDecision::Allow` 分支后先构造上面的 `ApprovedAccessSet` 再创建 execution `ToolContext`；Deny/Cancelled 分支不得构造 token。新增端到端测试锁死：Ask read_file 的 preview 0 次 open，用户 Allow 后 run 恰好读取目标；同一 token 对 sibling、下一 call 与 grep/list child 无效；bypass 对 Ask exact path 生效但对 Deny 仍为 0 次 open。

`host.rs`：在现有 `impl SessionWiring` **加字段和 `with_policy`，不要整段替换 `new()`**。

```rust
impl SessionWiring {
    pub fn new(provider_scope: ProviderScope) -> Self {
        Self { provider_scope, policy: SessionPolicy::default() } // 测试：无规则、bash Unrestricted
    }
    pub fn with_policy(mut self, policy: SessionPolicy) -> Self {
        self.policy = policy;
        self
    }
}
```

函数签名保持 `wiring: SessionWiring`（Task 3 已改）。生产 **禁止**在 host 内重新 `SessionWiring::new`。`crates/nanobuild/src/lib.rs` 的 `run()`：

```rust
let policy = session_policy_from_app_config(&cfg, &cwd)?;
let wiring = SessionWiring::new(sampler.provider_scope.clone()).with_policy(policy);
```

把同一 `wiring` 传给 `AgentHost::new_session_with_max_turns(..., wiring.clone())` **以及** `run_session_ui_*`。把 `wiring` 放进 `SessionUiOptions`（或并列参数），`session_ui.rs:154` 启动与 `:643` `/clear` → `replace_session` 都用 `options.wiring.clone()`，不得再构造 `SessionWiring::new(scope)` 把 policy 打回 Default。测试继续 `SessionWiring::new(scope)`。把 `wiring.policy` 写入 TurnCtx。

创建 `ToolContext` 时把 `ctx.policy` 的 read/write guards 注入 preview 与实际执行两个 context；preview 不得提前读取被 deny 的文件。`await_bash` 根据 task registry 中启动时保存的 policy decision 取回任务，不重新解析不存在的 command 参数。

- [ ] **Step 6: 配置接线**

`crates/nanobuild/src/config.rs`：`FileConfig` 增加

```rust
#[serde(default)]
permission: PermissionFileConfig,
#[serde(default)]
workspace: WorkspaceFileConfig,

#[derive(Default, Deserialize)]
struct PermissionFileConfig {
    #[serde(default)]
    rules: Vec<nanobuild_tools::PermissionRule>,
    #[serde(default)]
    disable_default_deny: bool,
}
#[derive(Deserialize)] // 不要 derive Default
struct WorkspaceFileConfig {
    #[serde(default)]
    writable_roots: Vec<PathBuf>,
    #[serde(default = "default_enforce_boundary")]
    enforce_boundary: bool,
    #[serde(default)] // false
    bash_requires_sandbox: bool,
}

impl Default for WorkspaceFileConfig {
    fn default() -> Self {
        Self {
            writable_roots: Vec::new(),
            enforce_boundary: true, // 禁止 derive(Default)：bool 默认 false，空配置会关掉写边界
            bash_requires_sandbox: false,
        }
    }
}
```

`AppConfig` 增加 `permission_rules: Vec<PermissionRule>`、`disable_default_deny: bool`、`writable_roots: Vec<PathBuf>`、`enforce_workspace_boundary: bool`、`bash_requires_sandbox: bool`。`ConfigError` 增加 `BadPermissionRule(String)`、`BadWritableRoot(String)`。

```rust
fn default_enforce_boundary() -> bool { true }

/// 放在 nanobuild，不是 SessionPolicy 的 inherent impl（orphan rule）。
pub fn session_policy_from_app_config(
    cfg: &AppConfig,
    cwd: &Path,
) -> Result<SessionPolicy, ConfigError> {
    let mut rules = Vec::new();
    if !cfg.disable_default_deny {
        rules.extend(default_sensitive_rules());
    }
    rules.extend(cfg.permission_rules.clone());
    let policy = PermissionPolicy::compile(&rules).map_err(|e| ConfigError::BadPermissionRule(e.to_string()))?;
    let writable_roots = resolve_writable_roots(cwd, &cfg.writable_roots)?; // 非法 root 阻止启动
    let bash_enforcement = if cfg.bash_requires_sandbox {
        BashEnforcement::RequireSandbox
    } else {
        BashEnforcement::Unrestricted
    };
    Ok(SessionPolicy {
        policy,
        writable_roots,
        enforce_workspace_boundary: cfg.enforce_workspace_boundary,
        bash_enforcement,
        sandbox_available: false, // 本计划不实现 OS sandbox
    })
}
```

`load_config` 中：把文件/默认映射进 `AppConfig`（`enforce_workspace_boundary` 取 `file.workspace.enforce_boundary`，空文件走 `WorkspaceFileConfig::default()` → true）。`PermissionPolicy::compile` 错误转换为配置错误并指出规则序号。相对 writable root 相对 canonical cwd 解析，再走 `canonicalize_nearest_existing`；非法/不可访问 root 阻止启动。`lib.rs` `run()` 只调用 `session_policy_from_app_config`，**仅当** `bash_requires_sandbox == true` 时为 RequireSandbox；path deny 与 `enforce_boundary` 不得触发该切换。

**生产默认：** 空 TOML + 空 CLI → 默认敏感 deny ON（read/edit）+ `enforce_boundary=true`（write 工具）+ bash Unrestricted。锁测试放在 `crates/nanobuild/tests/cli_config.rs`：

- `empty_config_allows_bash`：`load_config` → `session_policy_from_app_config` → **再经** `AgentHost::new_session_with_max_turns(..., wiring)`；`echo hi` 不被 `bash_verdict` 拒绝；`.env` 仍 Deny read
- `empty_config_enforces_write_boundary`：cwd 外 `write_file` Deny，文件未创建
- `/clear` 重建后上述默认仍在（session_ui 测试或 host 单测）

显式 bash Deny 规则（如 `rm *`）在 `--bypass` 下仍 Deny。Ask + `--bypass` 仍 Allow。README 必须写明：没有 OS sandbox，bash 可以读被 deny 的路径、写出 workspace。shell command split/match 用于 Ask/Allow/显式 bash Deny，不能当成文件边界。改掉现 README.md:230 / README.zh-CN.md:230 的「绝对路径原样使用。没有沙箱。」：write 工具受 cwd/writable_roots 约束；绝对路径不再原样可写；bash 仍无 OS sandbox。

- [ ] **Step 7: 补齐验收测试矩阵并全量运行**

追加测试：deny 顺序无关；`..`/existing symlink/nonexistent symlink-parent 路径 Edit 被 enforced boundary hard Deny；guard 后交换 symlink parent/leaf，anchored helper 仍阻止 root 外 read/write（delete 在 Task 7 复用同一 helper 再测）；accept_edits/bypass/grant 均不能放行 cwd 外 **write_file/search_replace**（bash 默认仍可执行）；invalid glob 阻止启动；无 path grep 与 list_dir 不读取/显示 deny 文件（**在 `implementations/grep.rs` / `list_dir.rs` 测试，不要只写 rules.rs 注释**）；Ask read_file/search_replace preview 不读，用户 Allow 或 bypass 后 exact path 可执行，token 对 sibling/下一 call/枚举 child 无效，Deny 仍拒绝；空配置经 `new_session_with_max_turns` 后 `echo hi` 不被 `bash_verdict` 拒绝，cwd 外 edit Deny，`--bypass` 可放行 bash；Ask + bypass 不弹窗；显式 `tool=bash` Deny 在 bypass 下仍拒绝；不可拆分 bash + Deny 规则在 bypass 下仍 Deny；`bash_requires_sandbox=true` 且无 sandbox 时任意 bash 在 bypass 下 Deny。

Run: `cargo test --workspace`
Expected: PASS。

- [ ] **Step 8: README + Commit**

README.md 与 README.zh-CN.md：

1. **改掉** tools 节「绝对路径原样使用。没有沙箱。」（约第 230 行）为：`write_file` / `search_replace` 受 cwd 与 `writable_roots` 约束，workspace 外路径 hard deny，`--bypass` 不能越过；bash 仍无 OS sandbox，可读被 deny 的路径、写出 workspace。Task 9 再随 delete_file 正式交付补充 delete 文案。
2. 同步增加：默认 bash 可用（与 Pi 一样无 sandbox）；默认敏感 deny 只作用于 read/edit 工具；可选 `[workspace] bash_requires_sandbox = true` 才会在无 sandbox 时拒绝全部 bash。permission 规则配置示例（TOML）、判定顺序（`deny > ask > allow`；**Deny** 在 `--bypass` 下生效，**Ask 不压过 bypass**）、Ask exact approval token、缺省 `action = deny` 且缺 pattern = 匹配该 tool 全部调用、逐路径 read 过滤、写边界语义。

```bash
git add crates/nanobuild-tools crates/nanobuild-shell crates/nanobuild Cargo.toml README.md README.zh-CN.md
git status --short
git diff --cached --name-only
git diff --cached --check
git commit -m "feat: add hard-deny permission rules and workspace write boundary"
```

staged 必须包含 `implementations/{read_file,grep,list_dir,write_file,search_replace}.rs`、`tool.rs`、`session_ui.rs`、`cli_config.rs`；delete_file/agent builtin 注册明确留到 Task 7 同一 commit。

---

### Task 6: JSONL schema version

**Files:**
- Modify: `crates/nanobuild-chat/src/{persist,handle,session_id,usage}.rs`
- Modify: `crates/nanobuild-shell/src/host.rs`（创建 session dir 时应用私有权限 helper）
- Test: `crates/nanobuild-chat/src/persist.rs` tests、`crates/nanobuild-chat/tests/persist.rs`、`session_id.rs` 扫描测试

**Interfaces:**
- Produces: 复用 Task 4 的 `persist::SCHEMA_VERSION: u32 = 2`（不要再定义第二个常量）、`MAX_JSONL_LINE_BYTES = 16 MiB`；`read_jsonl(path) -> ChatResult<(u32, Vec<ConversationItem>)>`（仅首个非空行 `{"schema_version":N}` 视为 header；无 header → (1, items)）；在 JSON decode 前拒绝超长完整行。新 spawn 与任何整体 rewrite 始终写 v2 header；legacy v1 单纯 load/append 保持 headerless，直到第一次 repair/replace/compact/rewind 的原子 rewrite 才升级。`N > SCHEMA_VERSION` 必须返回明确 UnsupportedSchema 错误，不能用当前类型静默读取未来格式，也不得 rewrite 该文件。
- Produces: `ensure_private_session_dir(path)` 与 `open_private_create` / `open_private_append` / atomic-replace helper（`pub(crate)`，Task 7 `append_point` 必须调用）；Unix 上 session dir=0700，conversation/meta/rewind/transaction/temp/backup 文件=0600，Windows 保持平台 ACL 默认并在文档中说明
- Produces: `scan_session_entries` 只接受文件名匹配会话 UUID 的 `*.jsonl`（`Uuid::parse_str(stem)` 成功且后缀 `.jsonl`），忽略 `*.jsonl.meta.json`、`*.jsonl.rewind_points`、`*.jsonl.tmp` 以及任何非会话 stem 的 `.jsonl`。**必须改**现码 `list_session_paths_newest_first_skips_non_jsonl`（`session_id.rs:154-169`）：`older.jsonl` / `newer.jsonl` 不是 UUID，收紧后列表为空；改成合法 UUID 文件名。
- 现有 `crates/nanobuild-chat/tests/persist.rs`：`appends_one_json_object_per_item_and_flushes`（`:33-40`）假定 3 行且每行都是 `ConversationItem`；spawn 写 header 后是 4 行。手工读 JSONL 必须跳过首个 schema header。`fills_missing_tool_results_with_interrupted` 对 rewrite 后的磁盘同样跳过 header。

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn new_session_starts_with_schema_header() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into()).await.unwrap();
    drop(chat);
    let first = std::fs::read_to_string(&path).unwrap().lines().next().unwrap().to_string();
    assert_eq!(first, r#"{"schema_version":2}"#);
}

#[tokio::test]
async fn legacy_file_without_header_loads_as_version_one() {
    // 手工写两行旧格式 item（无 header），read_jsonl 返回 (1, [user, assistant])；
    // 单纯 load/drop 后原文件字节完全不变。
}

#[tokio::test]
async fn legacy_append_stays_headerless_until_first_atomic_rewrite() {
    // load v1 后普通 push append 兼容 item，首行仍是旧 ConversationItem；
    // 随后的 replace_items/compact/rewind（任选其一）触发 atomic rewrite，首行才变 schema v2。
}

#[tokio::test]
async fn rewrite_preserves_header() {
    // spawn 后 replace_items，重新读文件首行仍是 header，且 load 后 items 正确
}

#[tokio::test]
async fn future_schema_is_rejected_without_rewriting_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let original = format!("{{\"schema_version\":{}}}\n{{\"type\":\"user\",\"content\":\"hi\"}}\n", persist::SCHEMA_VERSION + 1);
    std::fs::write(&path, &original).unwrap();
    let error = ChatStateHandle::load(path.clone(), "sys".into()).await.unwrap_err();
    assert!(error.to_string().contains("UnsupportedSchema") || error.to_string().contains("unsupported"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[tokio::test]
async fn oversized_jsonl_line_is_rejected_before_decode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let mut line = "x".repeat(MAX_JSONL_LINE_BYTES + 1);
    line.push('\n');
    std::fs::write(&path, &line).unwrap();
    let error = ChatStateHandle::load(path.clone(), "sys".into()).await.unwrap_err();
    assert!(!error.to_string().contains("xxx"));
    assert_eq!(std::fs::read_to_string(&path).unwrap().len(), line.len());
}

#[tokio::test]
async fn session_scan_ignores_rewind_and_meta_sidecars() {
    // 目录内同时有 {uuid}.jsonl、{uuid}.jsonl.rewind_points、{uuid}.jsonl.meta.json；
    // list_sessions 只返回真正的会话文件。
}

#[cfg(unix)]
#[tokio::test]
async fn session_artifacts_are_private() {
    // 新 session dir mode=0700；JSONL/meta 与 atomic temp 最终 mode=0600。
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p nanobuild-chat`
Expected: FAIL。

- [ ] **Step 3: 实现**

`persist.rs`：复用 Task 4 已定义的 `SCHEMA_VERSION`，不要重新声明。

```rust
// 已存在：pub(crate) const SCHEMA_VERSION: u32 = 2;

#[derive(Serialize)]
struct SchemaHeader { schema_version: u32 }

async fn write_header<W: AsyncWrite + Unpin + ?Sized>(writer: &mut W) -> ChatResult<()> {
    let mut line = serde_json::to_vec(&SchemaHeader { schema_version: SCHEMA_VERSION })?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}
```

`read_jsonl` 返回 `(u32, Vec<ConversationItem>)`：只对首个非空行检查 schema header；后续含 `schema_version` 的普通 JSON 不得静默跳过。version=1 只做内存兼容反序列化，不因 load 本身改写；version=2 正常读取；future version 返回 UnsupportedSchema。损坏/超限行的 tracing 只记 line number、byte size、error kind——删掉现码 `persist.rs:29` 的 `line = trimmed`。`rewrite_jsonl` 与 file-backed `spawn` 先写 header；Injected writer 是否需要 header 由显式 `PersistenceFormat` 决定，默认保持现有测试注入契约，避免向外部事件消费者突然多写一行。

`handle.rs load` 顺序（与现码每次 rewrite 不同）：

1. 读文件字节/header；future schema → 立即 UnsupportedSchema，**不 rewrite、不 apply_current_system**；
2. 解析 items（v1 无 header / v2 有 header）；
3. 内存中 `apply_current_system` + `fill_missing_tool_results`（跨过 Reasoning/BackendToolCall）；
4. 若 repair>0、`apply_current_system` 确实改变持久化 items，或调用 replace/compact/rewind 等本来就需要整体 rewrite 的 mutation，则原子 `rewrite_jsonl` 并升级为 v2；**不能仅因 version==1 在 load 时改写**；
5. 无 repair/mutation 的 v1 load 按 legacy append mode 打开，普通 push 继续写兼容 ConversationItem 行且不加 header；第一次整体 rewrite 才升级。

因此 legacy v1 的单纯 load/drop 与普通 append 保持原文件 headerless；第一次 repair/replace/compact/rewind 原子重写为 v2。不得在原文件开头非原子插入 header，也不得为了“顺手升级”让只读 resume 修改磁盘。actor/writer 必须保存当前 `PersistenceFormat::LegacyV1 | SchemaV2`，避免 append 路径误写 header。

所有 `jsonl_item_count`、usage anchor 和 rewind conversation cut 都只统计 `ConversationItem`，schema header 与空行不计入 item count。`session_id.rs` `scan_session_entries` 收紧为会话 UUID stem + `.jsonl` 后缀；sidecar 即使误用 `.jsonl` 后缀也不得进 `/resume` 列表。

所有后续 Task 创建的 sidecar、rewind journal、temp 和 backup 必须复用私有文件 helper，不能各自使用默认 `File::create` 或裸 `tokio::fs::OpenOptions::new().create(true).append(true)`（会得到 umask 0644）。导出例如 `persist::open_private_append(path) -> File`（Unix `mode(0o600)`）与 `open_private_create`。Unix 新建时用 `OpenOptionsExt::mode(0o600)`，并对复用的既有 session artifact 校验/收紧权限；session dir 创建后设为 0700。错误信息只含 artifact kind/安全路径标识，不打印 raw provider payload。

- [ ] **Step 4: 运行通过并全量回归**

Run: `cargo test --workspace`
Expected: PASS。`crates/nanobuild-chat/tests/persist.rs` 与 `session_id.rs` 的 UUID/header 断言必须一并改绿，不能只改 `read_jsonl` 签名。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-chat/src/persist.rs crates/nanobuild-chat/src/handle.rs crates/nanobuild-chat/src/session_id.rs crates/nanobuild-chat/src/usage.rs crates/nanobuild-shell/src/host.rs
git commit -m "feat: add JSONL schema version header to session files"
```

---

### Task 7: RewindState 快照生命周期（begin/capture/finalize）

**Files:**
- Create: `crates/nanobuild-chat/src/rewind.rs`
- Create: `crates/nanobuild-shell/src/session/rewind_state.rs`
- Create: `crates/nanobuild-tools/src/implementations/delete_file.rs`
- Modify: `crates/nanobuild-chat/src/lib.rs`
- Modify: `crates/nanobuild-tools/src/{bridge,permission,preview,lib,tool}.rs`、`crates/nanobuild-tools/src/implementations/{mod,read_file}.rs`（注册 delete_file、MutationIntent、SnapshotObserver、edit 分类；read_file 在真实 open 前 capture）
- Modify: `crates/nanobuild-agent/src/config.rs`、`crates/nanobuild-agent/tests/prompt.rs`（builtin tool 与测试加入 delete_file）
- Modify: `crates/nanobuild-shell/src/session/{mod,turn,tool_calls}.rs`、`crates/nanobuild-shell/src/host.rs`
- Modify: `crates/nanobuild-chat/src/session_id.rs`（防御：sidecar 即使误用 jsonl 后缀也不进列表）
- Test: chat/shell/tools/agent 的对应 tests

**Interfaces:**
- Consumes: Task 5 的 `normalize_path`/`resolve_path`。
- Produces:
  - `FileSnapshot { path: PathBuf, content: Option<String>, unix_mode: Option<u32> }`
  - `CheckpointTaint { BashExecuted, BackgroundTask, IncompleteCheckpoint(String), UnsupportedFile { path, reason }, SnapshotIo { path, message } }`（Serialize/Deserialize/Clone/Debug/PartialEq/Eq）
  - `RewindPoint { prompt_index: u64, before: BTreeMap<PathBuf, FileSnapshot>, after: BTreeMap<PathBuf, FileSnapshot>, taints: Vec<CheckpointTaint> }`（serde）；每个 prompt 都持久化，即使 maps 为空
  - `rewind::rewind_points_path(session: &Path) -> PathBuf`：`s.jsonl` → `s.jsonl.rewind_points`（**不要** `.jsonl` 后缀，否则 `scan_session_entries` 会把它当会话）。追加测试：目录内同时有会话 jsonl 与 rewind sidecar 时 `list_sessions` 只返回前者
  - `rewind::append_point(&Path, &RewindPoint) -> std::io::Result<()>`、`rewrite_points_atomic(&Path, &[RewindPoint]) -> std::io::Result<()>`、`load_points(&Path) -> Result<Vec<RewindPoint>, RewindLoadError>`；只容忍最后一行因崩溃被截断，中间坏行必须使文件 rewind unavailable，不能静默漏掉某轮；append/rewrite 都要求 index 严格递增
  - `SnapshotOutcome { Captured(FileSnapshot), Unsupported(String), Io(std::io::Error) }`；只有 anchored/no-follow open 确认 leaf NotFound 是 `content=None`，PermissionDenied/目录/特殊文件/symlink/reparse-point/非 UTF-8/>1 MiB 都不能伪装成“不存在”
  - `RewindState { session_path: PathBuf, current: Mutex<Option<RewindPoint>> }`（Arc 共享）；next index 由 chat actor/meta 单一持有
  - `RewindState::begin_prompt(index: u64)`、`capture_before(&self, cwd: &Path, raw_path: &str) -> CaptureStatus`、`mark_taint(...)`、`async finalize(&self) -> Result<(), RewindPersistError>`、`points_path(&self) -> PathBuf`；`CaptureStatus { Captured { existed: bool }, AlreadyCaptured { existed: bool }, Tainted }`
  - `ChatStateHandle::reserve_prompt_index()` 原子更新 meta；`push_indexed_user_message(text, index)` 把稳定 index 写入 UserItem
  - `MutationIntent { Write { raw_path }, Delete { raw_path } }` 与 `SnapshotObserver` 注入 ToolContext：仅 `read_file` 全文读取与 edit mutation（write_file/search_replace/delete_file）在执行前 `capture_before`。**grep/list_dir 不建内容快照**。每 prompt first snapshot wins
  - 本阶段提供 `delete_file`、不提供 rename；delete_file 删除前必须得到 `Captured/AlreadyCaptured { existed: true }`，否则本次 delete fail closed、不改文件；finalize 后 after 为 `None`，rewind 恢复内容与 unix mode。bash 删除因 taint 拒绝文件 rewind

- [ ] **Step 1: 写 rewind.rs 失败测试**

```rust
#[test]
fn first_before_snapshot_wins_and_after_last_wins() {
    let mut point = RewindPoint::new(3);
    let path = PathBuf::from("/tmp/a.rs");
    point.add_before(FileSnapshot { path: path.clone(), content: Some("v1".into()), unix_mode: None });
    point.add_before(FileSnapshot { path: path.clone(), content: Some("v2".into()), unix_mode: None });
    point.set_after(FileSnapshot { path: path.clone(), content: Some("v9".into()), unix_mode: None });
    point.set_after(FileSnapshot { path: path.clone(), content: Some("v10".into()), unix_mode: None });
    assert_eq!(point.before[&path].content.as_deref(), Some("v1"));
    assert_eq!(point.after[&path].content.as_deref(), Some("v10"));
}

#[tokio::test]
async fn points_roundtrip_through_append_only_jsonl() {
    let dir = tempfile::tempdir().unwrap();
    let path = rewind_points_path(&dir.path().join("s.jsonl"));
    let mut first = RewindPoint::new(1);
    first.add_before(FileSnapshot { path: dir.path().join("f.txt"), content: None, unix_mode: None });
    let second = RewindPoint::new(2);
    append_point(&path, &first).await.unwrap();
    append_point(&path, &second).await.unwrap();
    let loaded = load_points(&path).await.unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].prompt_index, 1);
    assert_eq!(loaded[1].prompt_index, 2);
}

#[tokio::test]
async fn duplicate_or_decreasing_prompt_index_is_rejected() {
    // 写入完整的 1,1 或 2,1 行，load_points 返回 RewindLoadError；不能静默排序/去重。
}

#[tokio::test]
async fn missing_middle_point_is_repaired_by_atomic_rewrite() {
    // points 已有 1,3，JSONL users 有 1,2,3；恢复合并 index=2 的 IncompleteCheckpoint 后
    // rewrite 为 1,2,3，不能把 2 append 到 3 后面。
}

#[tokio::test]
async fn prompt_without_file_changes_still_persists_checkpoint() {
    // begin_prompt(7) -> finalize；load 后存在 prompt_index=7 且 before/after/taints 为空。
}

#[cfg(unix)]
#[tokio::test]
async fn rewind_points_and_rewrite_temp_are_mode_0600() {
    // append/rewrite 后检查最终文件；fault hook 在 rename 前检查 temp mode。
}

#[test]
fn snapshot_skips_large_and_non_utf8_files() {
    // 1 MiB + 1 字节/非 UTF-8/目录 → Unsupported；
    // 普通文件 → Captured(content+mode)；不存在 → Captured(content=None)。
    // symlink/reparse-point：生产 capture_before 与 snapshot_file 必须使用同一 anchored/no-follow helper。
}

#[test]
fn permission_denied_is_not_treated_as_absent() {
    // 用注入 fs/mock 或权限 fixture 断言 SnapshotOutcome::Io，而不是 content=None。
}

#[test]
fn snapshot_uses_one_handle_and_bounded_read_across_races() {
    // fault hook 1：open 前把 leaf/parent 换成指向 root 外敏感文件的 symlink，必须 Unsupported/Io 且不读取 sentinel。
    // fault hook 2：metadata 后让同一 regular file 增长到 >1 MiB；Read::take(MAX+1) 检出 Unsupported，
    // 内存中从未分配/读取超过 MAX+1。不能使用 metadata(path) 后 std::fs::read(path)。
}

#[tokio::test]
async fn delete_file_requires_restorable_snapshot_and_safe_unlink() {
    // 普通 cwd 内 UTF-8 <=1 MiB regular file：capture existed=true 后 anchored unlink 成功；
    // 大文件、非 UTF-8、目录、symlink/reparse-point、cwd 外与 guard 后 path swap 均拒绝且原目标不变。
}
```

- [ ] **Step 2: 运行确认失败后实现 rewind.rs**

Run: `cargo test -p nanobuild-chat rewind`（Expected: FAIL）

```rust
// crates/nanobuild-chat/src/rewind.rs
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileSnapshot {
    pub path: PathBuf,
    /// None = 文件当时不存在。
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unix_mode: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CheckpointTaint {
    BashExecuted,
    BackgroundTask,
    IncompleteCheckpoint(String),
    UnsupportedFile { path: PathBuf, reason: String },
    SnapshotIo { path: PathBuf, message: String },
}

#[derive(Debug)]
pub enum SnapshotOutcome {
    Captured(FileSnapshot),
    Unsupported(String),
    Io(std::io::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum RewindLoadError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid rewind point at line {line}: {source}")]
    InvalidLine { line: usize, source: serde_json::Error },
    #[error("rewind prompt index is not strictly increasing at line {line}")]
    NonMonotonicIndex { line: usize },
}

#[derive(Debug, thiserror::Error)]
pub enum RewindPersistError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RewindPoint {
    pub prompt_index: u64,
    #[serde(default)]
    pub before: BTreeMap<PathBuf, FileSnapshot>,
    #[serde(default)]
    pub after: BTreeMap<PathBuf, FileSnapshot>,
    #[serde(default)]
    pub taints: Vec<CheckpointTaint>,
}

impl RewindPoint {
    pub fn new(prompt_index: u64) -> Self { /* maps empty */ }
    pub fn add_before(&mut self, snapshot: FileSnapshot) {
        self.before.entry(snapshot.path.clone()).or_insert(snapshot); // first-wins
    }
    pub fn set_after(&mut self, snapshot: FileSnapshot) {
        self.after.insert(snapshot.path.clone(), snapshot); // last-wins
    }
    pub fn mark_taint(&mut self, taint: CheckpointTaint) {
        if !self.taints.contains(&taint) {
            self.taints.push(taint);
        }
    }
}

pub fn rewind_points_path(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".rewind_points"); // 不是 .jsonl
    session.with_file_name(name)
}

pub async fn append_point(path: &Path, point: &RewindPoint) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    // helper 返回最后一个完整有效行的 end offset/index：若尾部是 crash-truncated bytes，
    // 先 truncate 到 end offset；若存在完整坏行则报错。要求 point.prompt_index > last_index。
    validate_and_repair_append_tail(path, point.prompt_index).await?;
    // 必须走 Task 6 的私有 helper；禁止裸 create/append（umask 0644）。
    let mut file = crate::persist::open_private_append(path).await?;
    let mut line = serde_json::to_vec(point).map_err(std::io::Error::other)?;
    line.push(b'\n');
    file.write_all(&line).await?;
    file.flush().await?;
    file.sync_data().await
}

pub async fn rewrite_points_atomic(path: &Path, points: &[RewindPoint]) -> std::io::Result<()> {
    // 先验证 prompt_index 严格递增；写同目录唯一 temp，flush+sync_data 后 rename，
    // 平台支持时 fsync parent。错误时保留原 points 文件。
}

pub async fn load_points(path: &Path) -> Result<Vec<RewindPoint>, RewindLoadError> {
    // 逐行读取；仅无结尾换行的最后一条解析失败可视为 crash-truncated tail 并丢弃。
    // 任意完整坏行/重复或倒退 prompt_index 返回错误，/rewind 拒绝文件操作。
}

pub fn snapshot_file(path: &Path) -> SnapshotOutcome {
    use std::io::Read;

    // `open_snapshot_nofollow` 复用 Task 5 的 capability-style helper：以批准 root/parent
    // directory handle 为 anchor，逐组件拒绝 symlink/reparse-point，并只打开一次 leaf。
    // 返回的 Absent 必须来自 anchored parent 对 leaf 的 NotFound，而不是任意祖先错误。
    let mut file = match open_snapshot_nofollow(path) {
        Ok(SnapshotOpen::Absent) => {
            return SnapshotOutcome::Captured(FileSnapshot {
                path: path.to_path_buf(), content: None, unix_mode: None,
            });
        }
        Ok(SnapshotOpen::File(file)) => file,
        Ok(SnapshotOpen::Unsupported(reason)) => return SnapshotOutcome::Unsupported(reason),
        Err(error) => return SnapshotOutcome::Io(error),
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => return SnapshotOutcome::Io(error),
    };
    if !meta.is_file() {
        return SnapshotOutcome::Unsupported("not a regular file".into());
    }
    // metadata 只用于早退；真正上限由同一 handle 的 bounded read 锁死，覆盖并发增长。
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_SNAPSHOT_BYTES + 1));
    if let Err(error) = file.by_ref().take((MAX_SNAPSHOT_BYTES + 1) as u64).read_to_end(&mut bytes) {
        return SnapshotOutcome::Io(error);
    }
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return SnapshotOutcome::Unsupported("file exceeds 1 MiB".into());
    }
    let content = match String::from_utf8(bytes) {
        Ok(content) => content,
        Err(_) => return SnapshotOutcome::Unsupported("file is not UTF-8".into()),
    };
    SnapshotOutcome::Captured(FileSnapshot {
        path: path.to_path_buf(),
        content: Some(content),
        unix_mode: unix_mode(&meta),
    })
}
```

禁止保留旧的 `symlink_metadata(path) -> size check -> std::fs::read(path)` 两次路径解析实现。`open_snapshot_nofollow` 与 write/delete helper 必须共享 root anchoring 和平台安全语义；如果平台无法保证不跟随 symlink/reparse-point，返回 Unsupported/Io 并 taint checkpoint，而不是降级为裸路径读取。

`lib.rs`：`pub mod rewind;`。

- [ ] **Step 3: 实现 RewindState + turn/tool_calls 钩子（失败测试先行）**

shell 测试：scripted 响应触发 `write_file`（AtomicPermission::allow_all），turn 结束后断言 `s.jsonl.rewind_points` 存在且含 1 个点：before content 为 None（新建），after content 为写入内容。文件扩展名不是 `jsonl`。

```rust
// crates/nanobuild-shell/src/session/rewind_state.rs
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use nanobuild_chat::rewind::{append_point, rewind_points_path, snapshot_file, RewindPoint};
use nanobuild_tools::{normalize_path, resolve_path};

pub struct RewindState {
    session_path: PathBuf,
    current: Mutex<Option<RewindPoint>>,
}

impl RewindState {
    pub fn new(session_path: PathBuf) -> Self { /* ... */ }

    pub fn begin_prompt(&self, index: u64) {
        *self.current.lock().expect("rewind point") = Some(RewindPoint::new(index));
    }

    pub fn capture_before(&self, cwd: &Path, raw_path: &str) -> CaptureStatus {
        let mut current = self.current.lock().expect("rewind point");
        let Some(point) = current.as_mut() else { return CaptureStatus::Tainted };
        // 快照键与 snapshot_file 必须同一路径策略：先 resolve，再由共享 capability helper
        // 解析 approved root + canonical relative target。canonical/anchor 失败必须直接记 SnapshotIo
        // taint，不能 lexical fallback 后继续读取；symlink/reparse-point/非 regular → Unsupported taint。
        let path = match canonicalize_snapshot_target(&resolve_path(cwd, raw_path)) {
            Ok(path) => path,
            Err(error) => {
                point.mark_taint(CheckpointTaint::SnapshotIo {
                    path: normalize_path(resolve_path(cwd, raw_path)),
                    message: error.to_string(),
                });
                return CaptureStatus::Tainted;
            }
        };
        if let Some(existing) = point.before.get(&path) {
            return CaptureStatus::AlreadyCaptured { existed: existing.content.is_some() };
        }
        match snapshot_file(&path) {
            SnapshotOutcome::Captured(snapshot) => {
                let existed = snapshot.content.is_some();
                point.add_before(snapshot);
                CaptureStatus::Captured { existed }
            }
            SnapshotOutcome::Unsupported(reason) => {
                point.mark_taint(CheckpointTaint::UnsupportedFile { path, reason });
                CaptureStatus::Tainted
            }
            SnapshotOutcome::Io(error) => {
                point.mark_taint(CheckpointTaint::SnapshotIo { path, message: error.to_string() });
                CaptureStatus::Tainted
            }
        }
    }

    pub fn mark_taint(&self, taint: CheckpointTaint) {
        let mut current = self.current.lock().expect("rewind point");
        if let Some(point) = current.as_mut() {
            point.mark_taint(taint);
        }
    }

    pub fn points_path(&self) -> PathBuf { rewind_points_path(&self.session_path) }

    pub async fn finalize(&self) -> Result<(), RewindPersistError> {
        let point = self.current.lock().expect("rewind point").take();
        let Some(mut point) = point else { return Ok(()) };
        let paths: Vec<PathBuf> = point.before.keys().cloned().collect();
        for path in paths {
            match snapshot_file(&path) {
                SnapshotOutcome::Captured(snapshot) => point.set_after(snapshot),
                SnapshotOutcome::Unsupported(reason) => point.mark_taint(
                    CheckpointTaint::UnsupportedFile { path, reason },
                ),
                SnapshotOutcome::Io(error) => point.mark_taint(
                    CheckpointTaint::SnapshotIo { path, message: error.to_string() },
                ),
            }
        }
        append_point(&self.points_path(), &point).await?;
        Ok(())
    }

}
```

`session/mod.rs`：`TurnCtx` 增加 `pub rewind: Arc<RewindState>`。
`session/turn.rs`：`process_conversation_turn` 开头先显式 `match ctx.chat.reserve_prompt_index().await`；失败走现有 `persistence_outcome`，不能在返回 `TurnOutcome` 的函数里直接使用 `?`。成功持久化 meta 后调用 `ctx.rewind.begin_prompt(prompt_index)`，再用 `push_indexed_user_message(user_text, prompt_index)` 持久化 UserItem。push 失败时 finalize 一个带 `IncompleteCheckpoint("indexed user persistence failed")` 的 checkpoint 并把会话降级；已经 reserve 的 index 永不回收或复用。
`session/tool_calls.rs`：Allow 分支 `bridge.call` 之前（:87 前）通过统一 mutation helper 处理 write/search_replace/delete：

```rust
if let Some(intent) = nanobuild_tools::mutation_intent_for(&ctx.cwd, &call.name, &args) {
    let captured = ctx.rewind.capture_before(&ctx.cwd, intent.raw_path());
    if matches!(intent, MutationIntent::Delete { .. })
        && !matches!(captured,
            CaptureStatus::Captured { existed: true }
                | CaptureStatus::AlreadyCaptured { existed: true })
    {
        push_tool_result(ctx, &call.id, "delete refused: a restorable before snapshot could not be captured".into()).await?;
        continue;
    }
}
```

（capture_before 内部使用 anchored canonical target。）bash 获准执行时立即 `mark_taint(BashExecuted)`；返回 background task ID 时再标 `BackgroundTask`。taint 是安全状态，不因命令看起来只读而省略。`delete_file` 必须返回 `MutationIntent::Delete` 并在 bridge.call 前 capture；未来 rename/edit 工具也必须实现统一钩子，不能靠工具名散落判断。

把 `RewindState` 作为 `SnapshotObserver` 注入 ToolContext：仅 `read_file`（即将全文读取的 regular file）与 write/search_replace/delete mutation 在 bridge.call 前 `capture_before`。**grep/list_dir 不 capture**，避免一次仓库扫描把 checkpoint 标 taint 并拒绝整轮文件 rewind。observer 维护每 prompt 256 files/16 MiB 上限，超限追加 `IncompleteCheckpoint("snapshot budget exceeded")` taint。policy deny 的路径不能触发 snapshot I/O；Ask 必须在最终 Allow/bypass 后、真实 mutation 前捕获。

`SessionWiring` 增加 `rewind: Arc<RewindState>`。**在现有 impl 上加字段和默认 rewind，保留 `with_policy`**，不要贴会覆盖旧方法的完整 impl：

```rust
impl SessionWiring {
    pub fn new(provider_scope: ProviderScope) -> Self {
        Self {
            provider_scope,
            policy: SessionPolicy::default(),
            rewind: Arc::new(RewindState::new(PathBuf::from("in-memory"))),
        }
    }
    pub fn with_policy(mut self, policy: SessionPolicy) -> Self { self.policy = policy; self }
    pub fn with_rewind(mut self, rewind: Arc<RewindState>) -> Self { self.rewind = rewind; self }
}
```

测试 `new()` 仍可用；生产 `finish_session` 用 `RewindState::new(chat.path())` 覆盖 `wiring.rewind`（policy 保持 caller 传入的值）。函数签名仍是 `wiring: SessionWiring`。`new_session_with_max_turns` 只覆盖 `provider_scope`，不得重建整个 wiring。
`session/turn.rs` 的 `spawn_turn_supervisor`：supervisor 内 `let outcome = match worker.await {...};` 之后、`guard.finish(outcome)` 之前，通过新增参数传入的 `rewind: Arc<RewindState>` 调 `rewind.finalize().await`。失败必须把 outcome 转为 persistence error/session degraded，不能只 warn 后继续。`spawn_turn_supervisor` 签名增加该参数，由 `SessionActor::start_turn` 传 `self.turn_ctx.rewind.clone()`。

`host.rs`：`finish_session` 把 `RewindState::new(chat.path())` 写入 `wiring.rewind`（或覆盖测试占位）。prompt index 只由 chat actor 的 meta 管理；load 时以 `max(meta.next_prompt_index, JSONL 中最大 prompt_index + 1, rewind points 最大 prompt_index + 1)` 修复旧/部分状态并原子回写。若 JSONL 有 indexed User 但缺对应 rewind point（崩溃发生在 append 前），合并带 `IncompleteCheckpoint` taint 的空 point：缺失 index 全部大于现有 max 时可顺序 append，否则必须用 `rewrite_points_atomic` 排成严格递增后整体替换；随后才接受新 prompt。旧 schema User 没有 index 且没有 rewind 文件时不伪造可 rewind 历史。

`reserve_prompt_index` 先递增再返回，第一个 prompt index 为 1 而不是 0。集成测试不得写「prompt 0」。

- [ ] **Step 4: 运行测试 + 取消/出错 turn 仍 checkpoint 测试**

追加测试：scripted 响应触发 write_file 后取消（用现有取消测试机制或 `SamplingError::Cancelled`），turn 结束后 rewind sidecar 仍有该 prompt 的点；read_file 实际 open 前产生 first-wins snapshot，deny 文件不产生 snapshot；grep/list_dir 即使打开很多文件也不增加 before map、不 taint；纯文本 prompt 也有空 checkpoint；MutationIntent fixture 覆盖 create/modify/delete（rename 本计划不交付），delete before 为 Some、after 为 None；bash/后台 bash checkpoint 被 taint；快照文件数/总字节超限被 taint；metadata 后文件增长只读 MAX+1 并 taint；parent/leaf symlink race 不读取 root 外 sentinel；reserve 后崩溃并 resume 不复用 index；sidecar 文件名不是 `.jsonl`，不出现在 session list。

Run: `cargo test --workspace`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-chat/src/rewind.rs crates/nanobuild-chat/src/lib.rs crates/nanobuild-tools/src/implementations/delete_file.rs crates/nanobuild-tools/src/implementations/mod.rs crates/nanobuild-tools/src/implementations/read_file.rs crates/nanobuild-tools/src/bridge.rs crates/nanobuild-tools/src/permission.rs crates/nanobuild-tools/src/preview.rs crates/nanobuild-tools/src/lib.rs crates/nanobuild-tools/src/tool.rs crates/nanobuild-agent/src/config.rs crates/nanobuild-agent/tests/prompt.rs crates/nanobuild-shell
git commit -m "feat: capture snapshots and add rewindable file deletion"
```

---

### Task 8: SessionCommand::Rewind + /rewind UI

**Files:**
- Modify: `crates/nanobuild-chat/src/{rewind,actor,commands,handle,persist}.rs`（plan/conflict/transaction journal + ChatRewindGuard）
- Modify: `crates/nanobuild-shell/src/session/{commands,actor,handle}.rs`（可选新建 `rewind_cmd.rs`）
- Modify: `crates/nanobuild/src/{input,session_ui}.rs`
- Test: shell 集成测试、input 单元测试

**Interfaces:**
- Consumes: Task 7 的 RewindState/rewind.rs、Task 4 的 `reseed_usage_for_rewind`/meta。
- Produces:
  - `rewind::plan_rewind(points: &[RewindPoint], target: u64) -> Vec<RewindFilePlan>`；`RewindFilePlan { path: PathBuf, restore_to: FileSnapshot, expected_now: FileSnapshot }`（取 ≥target 点中的最早 before / 最新 after，保留 mode/不存在状态）
  - `rewind::Conflict { path: PathBuf, kind: ConflictKind }`；`ConflictKind { ModifiedExternally, DeletedExternally, CreatedExternally }`
  - `rewind::detect_conflicts(plans: &[RewindFilePlan]) -> Vec<Conflict>`（读当前磁盘与 expected_now 比较）
  - `RewindTransaction { id, target, phase, file_backups, staged_files, conversation_tmp, meta_tmp, points_tmp }` 与 `<session>.rewind_txn.json` journal；phase 至少包含 Prepared/Applying/Committed/RollingBack
  - `prepare_rewind_transaction` 完成所有冲突/taint/权限/父目录/磁盘空间预检并落盘 journal；`commit` 使用相邻临时文件 + rename，失败回滚；session load 先 `recover_incomplete_rewind`
  - `ChatStateHandle::prepare_rewind(new_items, new_ledger, txn_id) -> ChatRewindGuard`：由 chat actor（JSONL writer 的唯一所有者）flush/sync、写 conversation/meta temp 并暂停其他 mutation；新 meta 保留 rewind 前单调递增的 `next_prompt_index`，只更新 `jsonl_item_count`/usage，绝不能把 next index 重置为 target；guard 的 commit 负责 rename 后重新打开 writer，abort/drop 恢复原状态。禁止 shell 直接替换 actor 正在持有的 JSONL 文件
  - `SessionCommand::Rewind { target: Option<u64>, respond_to: oneshot::Sender<RewindReport> }`
  - `RewindReport { target: Option<u64>, restored: Vec<PathBuf>, deleted: Vec<PathBuf>, conflicts: Vec<Conflict>, taints: Vec<CheckpointTaint>, recovered_transaction: bool, message: String }`（Clone/Debug/Default/PartialEq/Eq）
  - `SlashCommand::Rewind { target: Option<String> }`

- [ ] **Step 1: 写 plan_rewind/冲突失败测试**

```rust
#[test]
fn plan_uses_earliest_before_and_latest_after_across_points() {
    let mut p1 = RewindPoint::new(1);
    p1.add_before(FileSnapshot { path: "f".into(), content: Some("v1".into()), unix_mode: Some(0o644) });
    p1.set_after(FileSnapshot { path: "f".into(), content: Some("v2".into()), unix_mode: Some(0o644) });
    let mut p2 = RewindPoint::new(2);
    p2.add_before(FileSnapshot { path: "f".into(), content: Some("v2".into()), unix_mode: Some(0o644) });
    p2.set_after(FileSnapshot { path: "f".into(), content: Some("v3".into()), unix_mode: Some(0o644) });
    let plans = plan_rewind(&[p1.clone(), p2], 1);
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].restore_to.content.as_deref(), Some("v1"));
    assert_eq!(plans[0].expected_now.content.as_deref(), Some("v3"));
    // target=2 只覆盖 p2
    let plans = plan_rewind(&[p1, p2], 2);
    assert_eq!(plans[0].restore_to.content.as_deref(), Some("v2"));
}

#[tokio::test]
async fn conflict_detected_when_file_changed_after_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.txt");
    std::fs::write(&path, "external-edit").unwrap();
    let plan = RewindFilePlan {
        path: path.clone(),
        restore_to: FileSnapshot { path: path.clone(), content: Some("v1".into()), unix_mode: None },
        expected_now: FileSnapshot { path: path.clone(), content: Some("agent-v2".into()), unix_mode: None },
    };
    let conflicts = detect_conflicts(&[plan]).await;
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].kind, ConflictKind::ModifiedExternally);
}

#[test]
fn tainted_range_refuses_file_rewind() {
    // target..latest 任一点含 BashExecuted/UnsupportedFile/SnapshotIo 时，
    // prepare 返回 taints，且不创建 transaction journal、不写任何文件。
}

#[tokio::test]
async fn transaction_rolls_back_when_second_file_or_conversation_replace_fails() {
    // 注入第二个 rename 失败、conversation temp rename 失败两种 fault；
    // 断言全部文件、JSONL、meta、rewind points 恢复到调用前字节。
}

#[tokio::test]
async fn rollback_does_not_overwrite_external_edit_made_during_transaction() {
    // fault 注入在第一文件 apply 后模拟外部编辑，再让第二步失败；
    // rollback 报 recovery conflict、保留用户新内容和 journal/backup。
}

#[tokio::test]
async fn load_recovers_crash_after_files_before_conversation_commit() {
    // 人工构造 Applying journal + backups；load 先回滚或完成，再开放会话。
}

#[cfg(unix)]
#[tokio::test]
async fn transaction_journal_staging_and_backups_are_mode_0600() {
    // Prepared 阶段暂停，逐个检查 journal/temp/backup 权限后再 abort 清理。
}
```

- [ ] **Step 2: 运行确认失败后实现 plan/conflicts**

Run: `cargo test -p nanobuild-chat rewind`（Expected: FAIL）

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindFilePlan {
    pub path: PathBuf,
    pub restore_to: FileSnapshot,
    pub expected_now: FileSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind { ModifiedExternally, DeletedExternally, CreatedExternally }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict { pub path: PathBuf, pub kind: ConflictKind }

pub fn plan_rewind(points: &[RewindPoint], target: u64) -> Vec<RewindFilePlan> {
    let mut restore: BTreeMap<PathBuf, FileSnapshot> = BTreeMap::new();
    let mut expected: BTreeMap<PathBuf, FileSnapshot> = BTreeMap::new();
    for point in points.iter().filter(|p| p.prompt_index >= target) {
        for (path, snap) in &point.before {
            restore.entry(path.clone()).or_insert_with(|| snap.clone()); // 最早 before
        }
        for (path, snap) in &point.after {
            expected.insert(path.clone(), snap.clone()); // 最新 after
        }
    }
    restore.into_iter().map(|(path, restore_to)| RewindFilePlan {
        expected_now: expected.get(&path).cloned().unwrap_or_else(|| restore_to.clone()),
        path, restore_to,
    }).collect()
}

pub async fn detect_conflicts(plans: &[RewindFilePlan]) -> Vec<Conflict> {
    let mut conflicts = Vec::new();
    for plan in plans {
        let current = snapshot_file(&plan.path);
        let SnapshotOutcome::Captured(current) = current else {
            conflicts.push(Conflict { path: plan.path.clone(), kind: ConflictKind::ModifiedExternally });
            continue;
        };
        let mode_changed = cfg!(unix) && current.unix_mode != plan.expected_now.unix_mode;
        if current.content != plan.expected_now.content || mode_changed {
            let kind = match (&current.content, &plan.expected_now.content) {
                (None, Some(_)) => ConflictKind::DeletedExternally,
                (Some(_), None) => ConflictKind::CreatedExternally,
                _ => ConflictKind::ModifiedExternally,
            };
            conflicts.push(Conflict { path: plan.path.clone(), kind });
        }
    }
    conflicts
}
```

- [ ] **Step 3: SessionCommand::Rewind + actor 处理（失败测试先行）**

shell 集成测试（核心验收）：

```rust
#[tokio::test]
async fn rewind_restores_files_and_truncates_conversation() {
    // 1. scripted 两轮 write_file（prompt 1 写 a.txt=one，prompt 2 改为 two）。
    //    reserve_prompt_index 先递增再返回，第一个 index 是 1 不是 0。
    // 2. Rewind { target: Some(2) } → a.txt 恢复为 "one"；会话截断到 prompt 2 的 User 之前
    // 3. Rewind 报告 restored 含 a.txt
}

#[tokio::test]
async fn rewind_restores_file_deleted_by_delete_file() {
    // prompt 1 创建 a.txt；prompt 2 通过原生 delete_file 删除。
    // Rewind { target: Some(2) } 后内容与 unix mode 恢复，会话截到 prompt 2 User 前。
    // 同场景若删除后有外部重建/修改，则报告 CreatedExternally/ModifiedExternally 且不覆盖。
}

#[tokio::test]
async fn rewind_refuses_when_file_modified_externally() {
    // 两轮 write_file 后手工改文件 → Rewind → report.conflicts 非空，文件内容未被改动
}
```

`commands.rs`：

```rust
Rewind {
    target: Option<u64>,
    respond_to: oneshot::Sender<RewindReport>,
},
```

`RewindReport` 定义在 `session/commands.rs`（`#[derive(Clone, Debug, Default, PartialEq, Eq)]`；conflicts/taints 引用 `nanobuild_chat::rewind` 类型，nanobuild-shell 已依赖 nanobuild-chat）。

`ChatStateHandle::load`/session host 在返回可用 handle 之前调用 `recover_incomplete_rewind(session_path)`：Prepared 可安全删除 staging；Applying/RollingBack 根据 journal+backups 完成 rollback；Committed 清理备份/journal。恢复失败则该 session 以只读错误状态拒绝继续，不能让用户在未知的文件/JSONL 混合状态上追加 turn。

`SessionActor::run` 增加分支（模仿 Compact 的 idle-only 语义）：

```rust
Some(SessionCommand::Rewind { target, respond_to }) => {
    if self.running.is_some() || !self.queued.is_empty() {
        let _ = respond_to.send(RewindReport::error("a turn or queued prompt is already pending"));
        continue;
    }
    let report = run_rewind(&self.turn_ctx, target).await;
    let _ = respond_to.send(report);
}
```

`run_rewind(ctx, target)`（放 `session/rewind_cmd.rs` 新文件或 actor.rs 底部）：

```rust
async fn run_rewind(ctx: &TurnCtx, target: Option<u64>) -> RewindReport {
    let points = match nanobuild_chat::rewind::load_points(&ctx.rewind.points_path()).await {
        Ok(points) => points,
        Err(error) => return RewindReport::error(format!("rewind history is unavailable: {error}")),
    };
    let Some(target) = target.or_else(|| points.last().map(|p| p.prompt_index)) else {
        return RewindReport::error("no rewind points recorded yet");
    };
    let items = match ctx.chat.items().await { Ok(items) => items, Err(e) => return RewindReport::error(&e.to_string()) };
    // 使用持久化 prompt_index 精确定位，绝不能把全局 index 当成存活 User 序号。
    let Some(cut) = items.iter().position(|item| {
        matches!(item, ConversationItem::User(user) if user.prompt_index == Some(target))
    }) else {
        return RewindReport::error(
            "rewind target is not present in the remaining conversation; it may have been compacted",
        );
    };
    let selected: Vec<_> = points.iter().filter(|p| p.prompt_index >= target).cloned().collect();
    let taints: Vec<_> = selected.iter().flat_map(|p| p.taints.clone()).collect();
    if !taints.is_empty() {
        return RewindReport {
            target: Some(target),
            taints,
            message: "file rewind refused: checkpoint contains untracked or unsupported mutations".into(),
            ..Default::default()
        };
    }

    let plans = plan_rewind(&points, target);
    let new_items = items[..cut].to_vec();
    let remaining_points: Vec<_> = points.into_iter()
        .filter(|point| point.prompt_index < target)
        .collect();

    // prepare 内完成：再次 canonical/boundary/read-policy 校验、taint 检查、当前文件与
    // expected_after 冲突检查、备份/临时文件、conversation/meta/points 临时文件和 journal fsync。
    let new_ledger = TokenLedger::reseeded_for_items(&new_items); // rewind：清权威基线，不是 compact 比例重播
    let txn_id = uuid::Uuid::now_v7().to_string();
    let chat_guard = match ctx.chat.prepare_rewind(
        new_items,
        new_ledger,
        txn_id.clone(),
    ).await {
        Ok(guard) => guard,
        Err(error) => return RewindReport::error(error.to_string()),
    };
    let mut txn = match prepare_rewind_transaction(
        ctx,
        txn_id,
        target,
        &plans,
        chat_guard,
        &remaining_points,
    ).await {
        Ok(txn) => txn,
        Err(PrepareError::Conflicts(conflicts)) => return RewindReport::conflicts(target, conflicts),
        Err(error) => return RewindReport::error(error.to_string()),
    };

    // commit 每次替换前重验 expected_now；任一步失败使用备份回滚。
    // 崩溃遗留 journal 由下次 session load 的 recover_incomplete_rewind 处理。
    match txn.commit().await {
        Ok(report) => report,
        Err(error) => match txn.rollback().await {
            Ok(()) => RewindReport::error(format!("rewind failed and was rolled back: {error}")),
            Err(rollback) => RewindReport::error(format!(
                "rewind recovery required: commit={error}; rollback={rollback}"
            )),
        },
    }
}
```

事务细节必须写入实现测试而不是留作注释：`target` 是 prompt index，`txn_id` 是独立 UUID，二者不得复用；workspace 文件的 temp/backup/rename/unlink 全部复用 Task 5 的 approved-root anchored/no-follow helper，同目录临时文件保留 rename 原子性，不能在事务预检后退回裸绝对路径 API；原文件/不存在状态和 unix mode 进入 backup；删除先 rename 到 transaction backup 而不是直接 unlink；chat actor guard 预写并管理 conversation/meta，rewind points 预写临时文件；全部数据与 journal phase 变更后 fsync。每个 rename 前通过 handle 重新比较 expected snapshot。rollback 恢复某路径前还要确认当前值仍等于本 transaction 刚写入的值；若外部进程在 transaction 中途又改动，停止自动覆盖并保留 journal/backup，报告 recovery conflict。跨多个文件不存在单一 POSIX 原子提交，因此以 durable journal + deterministic rollback/recovery 提供会话级原子语义。commit/rollback 结束前 guard 不允许 Push/Replace/RecordUsage；`ChatRewindGuard` 在 prepare error/early return 时必须通过显式 abort 或 Drop 恢复 writer 与 mutation 通道，不能让会话永久暂停。SessionActor 的 idle 检查只是第一层，不能替代 chat actor 锁。

`session/handle.rs` 保持现有 `send()`；**不要**加 `rewind().await`。现码 `SessionHandle` 只有 `send()`（`handle.rs:49-51`），`/compact` 把 oneshot rx 存进 `compact_rx` 且有测试 `compact_does_not_block_prompt_input`。

- [ ] **Step 4: /rewind UI 接线（失败测试先行）**

`input.rs` tests 追加：`parse_input("/rewind") → Slash(SlashCommand::Rewind { target: None })`；`parse_input("/rewind 3") → target Some("3")`；非法参数（`/rewind abc`）→ Unknown 或错误提示（以现有 Unknown 风格为准）。实现：enum 增 `Rewind { target: Option<String> }`，parse 分支 `"/rewind" => SlashCommand::Rewind { target: parts.next().map(str::to_string) }`。

`session_ui.rs`：现码 `session_busy(queue, compact_rx)`（`:55-59`）以及所有透传 `compact_rx` 的函数（约 10 处，含 `handle_line` `:707+`、主 `select` `:345-357`、`replace_session` `:631`）必须扩成同时看 rewind。

```rust
fn session_busy(
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
) -> bool {
    queue.busy() || compact_rx.is_some() || rewind_rx.is_some()
}
```

`handle_line` 完全模仿 `/compact` 分支（:808-816）——`session_busy` 时提示先取消；否则 `handle.send(SessionCommand::Rewind { target, respond_to: tx })`，把 rx 存进 `rewind_rx`，**不在 handle_line 里 await**。主循环增加与 compact 并列的 `select` 臂：`rewind = async { rewind_rx.as_mut()?.await }`，完成后打印报告并 `rewind_rx = None`。SessionActor 在 idle 时 `await run_rewind`，若不把 `rewind_rx` 算进 busy，mailbox 里排队的 Prompt 会在 rewind 刚结束后立刻开新 turn。

事件循环收到报告后再打印：restored/deleted 文件列表、冲突清单（含 kind）、taint 清单、事务恢复状态和 message。tainted range 明确说明「文件未改动；本计划不提供 /fork，可用 /clear 开始新会话」，不提供静默 force overwrite。`print_help` 增加 `/rewind [N]` 一行，并写明不支持 `/fork`。

UI 测试：

- `rewind_does_not_block_prompt_input`（不在 handle_line 里 await，对标 compact）
- `rewind_in_flight_is_busy`：已有 `rewind_rx` 时 `/rewind` 与普通 prompt 都被拒绝，不入队

`/clear` 重建会话必须传入启动时同一份带 policy 的 `SessionWiring`（Task 5）。

- [ ] **Step 5: 运行全量测试**

Run: `cargo test --workspace`
Expected: PASS。

- [ ] **Step 6: Commit**

```bash
git add crates/nanobuild-chat crates/nanobuild-shell crates/nanobuild
git commit -m "feat: add transactional rewind with stable prompt checkpoints"
```

---

### Task 9: 跨模块集成验证 + 文档收尾

**Files:**
- Test: `crates/nanobuild-shell/tests/parity_matrix.rs`（新建；**不含**需要 `AppConfig`/`load_config` 的用例）
- Test: `crates/nanobuild/tests/cli_config.rs`（空配置经 host 的 bash + write boundary）
- Modify: `README.md`、`README.zh-CN.md`

**Interfaces:**
- Consumes: Tasks 1–8 全部产出。

- [ ] **Step 1: 按审计 §8 矩阵补集成测试**

在 `parity_matrix.rs` 用真实 `#[tokio::test]` 落地（不要只留编号列表）。至少包含：

```rust
#[tokio::test]
async fn messages_thinking_roundtrips_jsonl_and_encoder() { /* SSE → items → JSONL → load → encode_messages signature 字节一致 */ }

#[tokio::test]
async fn foreign_provider_scope_is_not_replayed() { /* 同 backend 不同 provider/model */ }

#[tokio::test]
async fn reasoning_only_turn_is_completed_not_empty() { /* TurnOutcome::Completed；JSONL 有 Reasoning */ }

#[tokio::test]
async fn empty_chat_completions_is_turn_empty() { /* items=[] → Empty，JSONL 无空 Assistant */ }

#[tokio::test]
async fn search_replace_preview_does_not_read_denied_env() { /* deny 后 preview 打开次数 0 */ }

#[tokio::test]
async fn globstar_env_matches_cwd_and_nested() { /* **/.env 匹配 .env 与 src/.env */ }

#[tokio::test]
async fn session_list_excludes_rewind_sidecar() { /* s.jsonl.rewind_points 不进 list_sessions */ }

#[tokio::test]
async fn grep_does_not_taint_checkpoint() { /* grep 大量文件后仍可文件 rewind */ }

#[tokio::test]
async fn compact_keeps_scaled_authoritative_total() { /* Complete 后 compact，authoritative 仍 Some */ }

#[tokio::test]
async fn rewind_target_uses_prompt_index_not_user_ordinal() { /* compact 后仍能按 User.prompt_index 定位 */ }

#[tokio::test]
async fn delete_file_roundtrips_through_checkpoint_and_rewind() { /* 原生 delete_file → before Some/after None → rewind 恢复内容+mode */ }
```

空配置默认值测试放在 `crates/nanobuild/tests/cli_config.rs`（shell 测试不能依赖 `nanobuild::load_config`）：

```rust
#[tokio::test]
async fn empty_app_config_allows_bash_and_enforces_write_boundary() {
    // load_config(空) → session_policy_from_app_config → new_session_with_max_turns(wiring)
    // echo hi：bash_verdict 为 None；read .env Deny；cwd 外 write_file Deny 且文件未创建
}
```

其余矩阵项（Responses raw byte-stable、usage Partial/Missing、Ask preview→批准执行、snapshot bounded/no-follow race、symlink boundary、delete restore/外部重建冲突、taint、transaction fault、future schema 不改写文件）若未在 Tasks 1–8 单测覆盖，这里补上。

**本阶段明确不测、矩阵里划掉：** `/fork`、rename 工具恢复、OS sandbox、并行工具、MCP。不要为划掉的项留空 `#[tokio::test]`。

- [ ] **Step 2: 运行矩阵测试**

Run: `cargo test -p nanobuild-shell --tests`
Expected: PASS。

- [ ] **Step 3: README 补 usage/rewind 文档**

README.md 与 README.zh-CN.md 同步新增：默认 bash 可用、工具层路径 deny 不约束 shell、可选 `bash_requires_sandbox`；Ask preview 不读内容、批准/bypass 只放行本次 exact path；`delete_file` 受 edit deny/workspace boundary 约束且可由 `/rewind` 恢复；`/rewind` 稳定 prompt index、事务恢复与限制（UTF-8、1 MiB、unsupported/tainted checkpoint 会拒绝文件 rewind、compact 后已移除 target 明确拒绝）；**本版本不提供 `/fork` 或 rename**；JSONL/meta 共用 `SCHEMA_VERSION = 2`，legacy v1 只在第一次原子 rewrite 时升级；Complete/Partial/Missing usage 语义；provider scope 与 raw byte-stable 隔离。确认 Task 5 已改掉「绝对路径原样使用。没有沙箱。」，不要又写回去。

- [ ] **Step 4: 最终门禁**

Run:

```bash
cargo fmt --all
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
git diff --check
```

Expected: 全部通过。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-shell/tests/parity_matrix.rs crates/nanobuild/tests/cli_config.rs README.md README.zh-CN.md
git diff --cached --check
git commit -m "test: add cross-module parity validation for provider state, usage, deny rules, and rewind"
```

---

## Self-Review 结果

1. **NB-PARITY-001**：Tasks 1–3 覆盖 provider/model scope、`ProviderRawItem` 原始 JSON 片段 byte-stable、cross-provider 拒绝、Responses `RawValue` terminal fallback、JSONL/load/encoder 临时 wire 清洗；reasoning-only 为 Completed；空 Chat Completions `items=[]` 仍为 Empty，不持久化 `Assistant("")`。`fill_missing_tool_results` 跨过新 item。无 `x-grok-*`、无未使用的 `ContentPart`。
2. **NB-PARITY-002**：Complete-only 权威基线；Partial/Missing/全 0 回退估算；Messages cache 桶加进 `input_tokens`（Anthropic 的 `input_tokens` 是未缓存部分），Responses/CC 的原生 input 已是全量、只填 `cached_input_tokens`。三条 SSE 数字 fixture 锁死。`reseeded_for_items` 与 `reseed_after_compaction` 不得共用。
3. **NB-PARITY-003**：globset + Grok `path_match_forms`（绝对/相对/`./`，无 basename）。guard 落在 `implementations/{read_file,grep,list_dir,write_file,search_replace,delete_file}.rs` 与 `tool.rs`。Ask preview/枚举不读，最终批准/bypass 通过 call/rule-bound approval token 执行：pattern path 为 exact，pattern=None 才可 CallWide；Deny 永远不进 token。write/delete/snapshot 使用 anchored/no-follow I/O 消除 guard 后路径交换。生产 policy 经 `session_policy_from_app_config` 传入 `new_session_with_max_turns`（含 `/clear`），host 不在内部 `SessionWiring::new` 丢掉字段。`WorkspaceFileConfig` 手写 Default（`enforce_boundary: true`）。Deny 压过 bypass；Ask 不压过 bypass。空配置经 host 锁：bash 开、`.env` Deny read、cwd 外 edit Deny。README 改掉「绝对路径原样使用」。
4. **NB-PARITY-004**：稳定 prompt index（从 1 起）、每 prompt checkpoint、sidecar 非 `.jsonl`、grep 不建快照、单 handle bounded snapshot、taint 拒绝文件 rewind、原生 delete_file 的 before Some/after None 与恢复、事务 journal。`session_busy` 含 `rewind_rx`。`append_point` 走 Task 6 私有 0600 helper。legacy v1 load/append 不改写，第一次 repair/replace/compact/rewind 才原子升级；JSONL header 现有 persist/session_id 测试一并改。`/fork`、rename、OS sandbox 不交付。
5. **兼容与提交**：UserItem `content + images`；JSONL/meta 共用 `SCHEMA_VERSION = 2`；`nanobuild-chat` 加 `serde`；`ApiBackend` 加 `Hash`；`SessionWiring` pub use。Tasks 1–3 首次提交含完整 `crates/nanobuild-chat`（actor/commands/tests）。提交前对 index 做 `cargo check`。
6. **计划修订**：globset；preview 后置；reasoning-only Completed；默认打开 bash；host 真正吃进 policy、I/O 落点进 Files、空 CC Empty、serde Default vs 写边界、Ask/bypass、path forms 无 basename、cache 算术 fixture、0600 helper、persist/UUID 测试、`session_busy`+rewind、`with_policy` 不被 Task 7 覆盖。第三次审核补上：Ask exact approval token、Responses raw lexical bytes、legacy v1 延迟原子升级、single-handle bounded/no-follow snapshot 与原生 delete_file rewind。
