# AUTO 自动审批与可配置小模型（`[small_model]`）设计

日期：2026-12-01  
状态：待评审  
范围：`crates/protocol`、`crates/sampler`、`crates/tools`、`crates/mcp`、`crates/agent`、`crates/chat`、`crates/shell`、`crates/acp`、`crates/tandrio`、`docs/configuration.md`  
参考：Qwen Code（`~/work/ossp/qwen-code`）：`packages/core/src/permissions/{autoMode.ts, classifier.ts, classifier-transcript.ts, classifier-prompts/system-prompt.ts}`、`packages/core/src/tools/mcp-classifier-input.ts`、`packages/core/src/utils/sideQuery.ts`、`packages/core/src/services/sessionTitle.ts`  
姊妹 spec：[providers 与 effort 设计](file:///Users/wjs/work/ossp/tandrio/docs/superpowers/specs/2026-09-28-providers-and-effort-design.md)、[TUI 会话标题与 /rename](file:///Users/wjs/work/ossp/tandrio/docs/superpowers/specs/2026-09-11-tui-session-rename-design.md)、[Tool RW 准入屏障](file:///Users/wjs/work/ossp/tandrio/docs/superpowers/specs/2026-11-13-tool-rw-admission-barrier-design.md)、[Shell AST 只读并行派发](file:///Users/wjs/work/ossp/tandrio/docs/superpowers/specs/2026-11-30-shell-readonly-ast-parallel-design.md)

---

## 1. 背景与动机（Intent & Why）

当前 Tandrio 仅提供三种权限模式：`default`（每次写/执行前问人）、`accept-edits`（仅自动放行工作区写操作，其余继续问人）和 `always-approve`（全放行）。在实际工程任务中，`default` 弹窗过于频繁，`always-approve` 缺乏风险隔离，而 `accept-edits` 面对 `bash` 测试命令或只读/轻量 MCP 调用仍需要人工逐次确认。

同时，主会话模型（如高能力推理模型）每次往返的 token 消耗和时延都很高；把**审批分类**、**会话标题生成**、**难度分类**等高频辅助任务直接交给主模型既慢又贵。

本次设计同时引入两项互补能力：

1. **AUTO 自动审批模式（`PermissionMode::Auto`）**：参考 Qwen Code AUTO 模式，对未命中静态规则的工具调用走三层过滤——第一层工作区内编辑快路径 → 第二层安全工具白名单 → 第三层 LLM 审批分类器；安全操作自动放行，拿不准的一律回退问人。
2. **可配置小模型（`[small_model]`）**：在 `~/.tandrio/config.toml` 中通过极简的两字段（`provider` + `model`）指向 `[[providers]]` 里已登记的模型，复用其端点、协议与密钥，支持本地 Ollama（`auth_scheme = "none"`，内容不出本机）；未配置时审批分类与难度分类自动回退主模型（会话标题生成除外：未配置时不调用任何模型、不回退主模型，保留现有截取预览方式）。代码层按**辅助角色**而非模型做抽象，使标题生成、难度分类与审批分类共用同一调用接口，并可独立演进。

Tandrio 现有架构已为本方案提供了良好基础：
- [rules.rs](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/rules.rs#L551-L677) 的 `PermissionPolicy::evaluate_all` 已严格实现 `Deny > Ask > Allow > None(default)`；
- [config.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/config.rs#L509-L571) 的 `[[providers]]` + `[[providers.models]]` 仅要求 `id`，且原生支持 `auth_scheme = "none"`；
- [conversation.rs](file:///Users/wjs/work/ossp/tandrio/crates/protocol/src/conversation.rs#L466-L471) 的 `SessionMetaItem` 已带有 `manual: bool`，天然区分用户手动 `/rename` 与自动生成标题；
- [thinking.rs](file:///Users/wjs/work/ossp/tandrio/crates/protocol/src/thinking.rs#L5-L98) 已实现 `ThinkingLevel` 与 `clamp_thinking_level`，可直接给分类器强制下发 `Low` 档；
- [protocol/conversation](file:///Users/wjs/work/ossp/tandrio/crates/protocol/src/conversation.rs) 与 [sampler/actor.rs](file:///Users/wjs/work/ossp/tandrio/crates/sampler/src/actor.rs#L575-L647) 已统一三套后端协议（Chat Completions / Responses / Messages）的编码与 SSE 解析。

---

## 2. 目标、非目标与反目标（Goals, Non-Goals, Anti-Goals）

### 目标（Goals）

1. **`PermissionMode::Auto` 全链路贯通**：覆盖 CLI（`--auto`）、TUI（`/auto`、`Shift+Tab` 循环、Footer 标签、`/settings`、权限卡片分类器原因展示）、ACP（`"auto"` 模式）与子 Agent（`ChildPermissionHandle` 实时跟随父会话模式）。
2. **严格裁决偏序**：权限裁决始终保持 **`deny > ask > allow > default`**；AUTO 三层审批仅在静态策略评估返回 `default`（`None`）时介入。
3. **三层审批机制（对齐 Qwen AUTO）**：
   - 第一层：工作区内编辑快路径（仅限内置 `write_file` / `edit_file`，排除受保护自修改/持久化路径与仓库外路径）；
   - 第二层：安全工具白名单（仅限内置只读/元数据工具，MCP 工具永不进白名单）；
   - 第三层：LLM 审批分类器（输出仅认 `allow` / `block` 两档，`block` 映射为权限裁决 `Ask` 问人；`temperature = 0`；思考档 `Low`；第一阶段调 `[small_model]` 超时 10 秒，超时后若与主模型不同则主模型再审一次 30 秒，若未配置 `[small_model]` 或与主模型相同则第一阶段直接采用 30 秒且不二次重试；任意超时、报错或解析失败均按 `block` 即问人处理）。
4. **工具安全投影 `classifier_input()`**：每个工具默认返回空字符串 `""`，绝不泄漏原始参数给分类器；仅显式 override 的工具才将路径、shell 命令、URI 等安全相关字段脱敏投影出来；MCP 工具默认走有界 JSON 投影（含截断标志与显式截断标记）。
5. **`[small_model]` 极简配置**：仅 `provider` 与 `model` 两字段，复用对应 `[[providers]]` 登记的端点、协议、鉴权和请求头；支持本地 Ollama；未配置或配置无效时（配置无效发出非致命 warning），审批分类与难度分类回退主模型，但会话标题角色除外（不调用任何模型、不回退主模型，走现有截取预览方式）。
6. **按角色抽象的辅助模型层**：`AuxModelRole::{SessionTitle, DifficultyClassify, ApprovalClassify}` 共用统一路由器与客户端接口，未来可零侵入地按角色切到不同模型。
7. **先接入三大辅助角色**：`ApprovalClassify`（AUTO 第三层）、`SessionTitle`（仅在 `[small_model]` 已配置且可用时于首轮实质交互完成后后台异步生成，不覆盖 `manual: true`；未配置或连接不可用时跳过且不回退主模型，保留现有截取预览）和 `DifficultyClassify`（`/effort auto` 下按任务难度自动定档，固定标签 `simple | medium | complex` 分别映射 `low | medium | high` 并对当前模型 `thinking_map` 夹档，解析失败或超时 4 秒回退默认档）。每个角色独立提示词、独立输出契约、独立超时与静默降级，绝不向主流程抛错。

### 非目标（Non-Goals）

1. 不抄 OMP 的本地下载权重 + 内嵌推理运行时（本地推理通过 `[[providers]]` 配置 Ollama 等外部服务实现）。
2. 独立于任务难度分类的细粒度思考程度分类（如按模型预算/推理深度独立分类）暂不接入，本次仅在 `AuxModelRole` 中预留扩展位。
3. 不在 `config.toml` 中为每个角色单独拆配置节（v1 仅提供统一 `[small_model]`）。
4. 不在 v1 引入仓库目录内 `.tandrio` 配置文件加载 `[small_model]`、组织策略下发或连续拒绝自动退出 AUTO 的熔断器（`denialTracking` 留作后续增强）。

### 反目标（Anti-Goals）

1. **禁止**任何快速路径或分类器覆盖静态 `Deny`、工作区写边界、`bash_requires_sandbox`、会话记忆拒绝或静态 `Ask` 规则。
2. **禁止**分类器将 `block` 或不可用结果映射为 `Deny`——`Deny` 严格留给静态规则与硬边界，`block` 必须映射为 `Ask`（问人）。
3. **禁止** MCP 工具进入第一层或第二层快路径。
4. **禁止**未 override `classifier_input()` 的工具向分类器裸传原始 JSON 参数；禁止向分类器转录传入 assistant 文本或 tool result 原文（防止自注入与外部提示词注入）。
5. **禁止**标题生成、难度分类、审批分类中的任何网络/解析/超时错误向上抛出中断主会话 turn。
6. **禁止**第三层异步分类器在 `StreamToolDispatcher` 的 `automatic_only = true` 提前派发通道内执行。

---

## 3. 约束条件（Constraints）

- **Crate 单向依赖约束**（[docs/architecture.md](file:///Users/wjs/work/ossp/tandrio/docs/architecture.md#L27-L68)）：`protocol` ← `sampler` / `tools` / `chat` ← `mcp` / `agent` ← `shell` ← `acp` / `tandrio`。不得引入反向依赖；`PermissionHandle` 仍由 `tools` 定义，小模型路由与分类器运行时位于 `shell`。
- **裁决偏序约束**：`Deny > Ask > Allow > Default`。当 `PermissionHandle::bypass()` 为 `true` 时维持现有行为（除静态 `Deny`、写边界与 `bash_requires_sandbox` 外直接放行）；当静态策略返回 `PolicyVerdict::Ask`（`forced_ask`）时必须先于 `remembered_allow` / `is_granted` 及任何 AUTO 快路径/白名单生效（修复现有 `CallAdmission::automatic` 在检查 `forced_ask` 前提前放行 `remembered_allow` 的优先级漏洞）；`auto_approve()` 仅在非 `bypass` 且静态规则结果为 `Default` 时生效，且与非 AUTO 默认分支的旧白名单（`AUTO_ALLOW_TOOLS`）显式分离。
- **流式并发栅栏约束**：[tool_calls.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L1156-L1358) 中 `StreamToolDispatcher` 在流式阶段经 `is_early_eligible` 提前派发只读工具，而 `Coordinator` 与 `preflight_one`（[tool_calls.rs#L1970-L1990](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L1970-L1990)、[tool_calls.rs#L2588-L2690](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L2588-L2690)）以 `automatic_only = true` 约束乱序重排与免确认路径。第一层（工作区内编辑快路径）与第二层（安全白名单）属于纯同步确定性判定，可保留 `automatic` 资格；凡需进入第三层异步 LLM 分类器的调用，`admission.automatic(...)` 必须返回 `false`，等待正常顺序 preflight 执行并响应 `CancellationToken`。
- **远程工作区与 ACP 约束**：远程逻辑路径使用 `WorkspaceIdentity::roots()` 与 `logical_workspace_path` 判断是否在当前工作区内，禁止对远程路径执行本机 `fs::canonicalize`；ACP `ConfigView`（[crates/acp/src/config.rs](file:///Users/wjs/work/ossp/tandrio/crates/acp/src/config.rs#L21-L162)）需暴露 `"auto"` 模式。
- **Anthropic Messages / Reasoning 模型 `temperature` 兼容约束**：在启用 `ReasoningRequest::MessagesAdaptive` 时，Messages 编码器必须省略 `temperature` 字段（Anthropic 自适应思考开启时拒绝非 `1` 的 `temperature`）；若第三方 provider 因携带 `temperature = 0` 返回 4xx 错误，分类器视作不可用并安全降级为 `block`（问人）。
- **向后兼容约束**：`PermissionHandle`（[crates/tools/src/permission.rs](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/permission.rs#L340-L379)）新增方法必须提供默认实现，确保既有 20+ 测试桩无需逐一改写即可通过编译；`SessionMetaItem` 保持现有 JSONL schema 不变。

---

## 4. 关键决策与方案对比（Key Decisions & Approaches）

| 决策点 | 选定方案 | 放弃方案 | 理由与默认值说明（Our Call） |
| --- | --- | --- | --- |
| 小模型运行方式 | 复用 `[[providers]]` 登记的远程或本地端点（如 Ollama） | 内嵌推理运行时 + 自动下载本地权重（OMP 风格） | 避免二进制膨胀、CUDA/Metal 兼容及权重管理复杂度；本地 Ollama 配 `auth_scheme = "none"` 即可实现内容不出本机 |
| `[small_model]` 配置形状 | `[small_model]` 仅配 `provider` + `model` 两字段 | 单独配置 `base_url` / `api` / `api_key` | 复用 `[[providers]]` 单一事实源，防止协议、地址和鉴权配置漂移 |
| 辅助任务抽象维度 | 按**角色**（`AuxModelRole`）抽象接口，统一接入 `AuxModelRouter` | 直接在业务代码里各调各的 `small_model` 请求 | 先共用同一个 `[small_model]`，未来将不同任务拆给不同模型时零改动调用方 |
| 侧路请求通道 | `sampler::complete_once` 复用既有三协议编码与 SSE 累加器 | 另起一套非流式 HTTP/JSON 解析器 | 三协议编码与错误脱敏已完备；流式传输天然保活网关且支持任意时刻精确取消 |
| 第一层快路径范围 | 严格限定当前工作区/仓库根内，并排除受保护路径（Our Call） | 允许所有 `writable_roots` 或不设受保护文件清单 | 对齐 Qwen `autoMode.ts`：不包含额外 `writable_roots`，且把 `.git/`、`.tandrio/`、`AGENTS.md`、构建/CI/钩子配置等持久化或自修改面交给第三层分类器审查 |
| 第二层安全白名单 | 明确内置白名单，排除 MCP 与 `spawn_agent` / `send_agent_message`（Our Call） | 直接复用 `AUTO_ALLOW_TOOLS` 全部成员 | `spawn_agent` / `send_agent_message` 会把指令注入另一活跃 Agent；对齐 Qwen `autoMode.ts` 交由分类器审核跨 Agent 指令（其余只读/元数据内置工具保留白名单） |
| 未配小模型时的超时 | 阶段 1 已直接调主模型时直接采用 30 秒且不二次重试（Our Call） | 仍先 10 秒再对同一主模型重复审 30 秒 | 避免对同一慢主模型连续打两次相同请求，对齐 Qwen `mainModel !== fastModel` 判断 |
| 难度分类接入方式 | 接入 `/effort auto`：`Simple/Medium/Complex` 映射 `Low/Medium/High` 并夹档（Our Call） | 仅产出无消费端的孤立枚举或改动持久化 `RouteItem` schema | 明确消费语义且不改磁盘 schema：用户选 `/effort auto` 时每轮首采样前由小模型 4 秒分类，失败/超时回退 `default_thinking_level`；手动 `/effort <具体档位>` 时关闭 `effort_auto` 并跳过分类 |
| CLI 权限开关冲突处理 | `--auto` / `--bypass` / `--accept-edits` 严格互斥，同时传入两个及以上即 `exit(2)` 报错退出 | 按 `if` 顺序静默取高权限或忽略其一 | 权限是安全边界，静默提权比启动报错更危险；过去 `--bypass --accept-edits` 静默取 `bypass` 只是两个 `if` 顺序的偶然结果，统一收口为启动报错 |

---

## 5. 详细设计（Chosen Design）

### 5.1 `crates/protocol`：请求级 `temperature` 与 `UserItem.user_authored_text` 支持

1. 在 [crates/protocol/src/conversation.rs](file:///Users/wjs/work/ossp/tandrio/crates/protocol/src/conversation.rs#L540-L606) 中为 `ConversationRequest` 增加仅用于线上发送的非持久化字段 `temperature: Option<Temperature>` 与 `pub fn with_temperature(mut self, temperature: Temperature) -> Self`：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Temperature(u32); // 保存 f32::to_bits()，保证 ConversationRequest 继续满足 Eq

impl Temperature {
    pub const ZERO: Self = Self(0.0f32.to_bits());

    pub fn new(value: f32) -> Option<Self> {
        if value.is_finite() && (0.0..=2.0).contains(&value) {
            // 规范化 -0.0 为 +0.0
            let normalized = if value == 0.0 { 0.0 } else { value };
            Some(Self(normalized.to_bits()))
        } else {
            None
        }
    }

    pub fn as_f32(self) -> f32 {
        f32::from_bits(self.0)
    }
}
```

- `ConversationRequest` 新增：
  ```rust
  #[serde(default, skip_serializing, skip_deserializing)]
  pub temperature: Option<Temperature>,
  ```
- 三套编码器同步写入：
  - [chat_completions.rs](file:///Users/wjs/work/ossp/tandrio/crates/protocol/src/conversation/chat_completions.rs)：若 `req.temperature` 为 `Some(t)`，写入 `body["temperature"] = json!(t.as_f32())`。
  - [responses.rs](file:///Users/wjs/work/ossp/tandrio/crates/protocol/src/conversation/responses.rs)：若 `req.temperature` 为 `Some(t)`，写入 `body["temperature"] = json!(t.as_f32())`。
  - [messages.rs](file:///Users/wjs/work/ossp/tandrio/crates/protocol/src/conversation/messages.rs)：仅当 `req.temperature` 为 `Some(t)` **且** `!matches!(req.reasoning, ReasoningRequest::MessagesAdaptive { .. })` 时写入 `body["temperature"]`。

2. 在 [UserItem](file:///Users/wjs/work/ossp/tandrio/crates/protocol/src/conversation.rs#L217-L233) 上新增向后兼容的可选字段，保留用户亲手输入的文本来源，使主模型仍接收完整拼接后的 `content`（含附加资源正文），而辅助审批/标题可严格隔离嵌入附件：
   ```rust
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub user_authored_text: Option<String>,
   ```
   历史 JSONL 未携带该字段时反序列化为 `None`，对既有持久化与主采样编码器零影响。

---

### 5.2 `crates/sampler`：执行器绑定的一次性侧路采样 `OneShotSampler` 与 `complete_once`

新建 `crates/sampler/src/one_shot.rs`，并在 [crates/sampler/src/lib.rs](file:///Users/wjs/work/ossp/tandrio/crates/sampler/src/lib.rs) 公开导出：

```rust
#[derive(Debug, thiserror::Error)]
pub enum OneShotSamplingError {
    #[error("sampling request timed out")]
    Timeout,
    #[error("sampling cancelled")]
    Cancelled,
    #[error("insufficient context headroom for one-shot sample (available={available}, minimum={minimum})")]
    BudgetShortfall { available: u32, minimum: u32 },
    #[error(transparent)]
    Access(#[from] SamplingAccessError),
    #[error(transparent)]
    Sampling(#[from] SamplingError),
}

pub struct OneShotSampler {
    client: reqwest::Client,
    guarded: Option<GuardedOneShot>, // 持有 source: Arc<dyn SamplingAccess>, identity: Arc<()>, owner: SamplingOwner
    budget: Option<Arc<protocol::ContentBudget>>,
}

impl OneShotSampler {
    pub fn native(client: reqwest::Client) -> Self;
    pub fn guarded(
        client: reqwest::Client,
        access: Arc<dyn SamplingAccess>,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Self;
    pub fn begin_turn(&self, scope: &ProviderScope) -> Result<SamplingPermit, SamplingAccessError>;
    pub async fn complete_once_with_permit(
        &self,
        permit: &SamplingPermit,
        request: impl Into<protocol::RequestPayload>,
        max_output_tokens: u32,
        timeout: std::time::Duration,
        cancel: &CancellationToken,
    ) -> Result<ConversationResponse, OneShotSamplingError>;
}

pub async fn complete_once(
    client: &reqwest::Client,
    config: &SamplerConfig,
    request: &ConversationRequest,
    max_output_tokens: u32,
    timeout: std::time::Duration,
    cancel: &CancellationToken,
) -> Result<ConversationResponse, OneShotSamplingError>
```

实现要点：
1. **复用既有链路**：使用 [client.rs](file:///Users/wjs/work/ossp/tandrio/crates/sampler/src/client.rs) 的 `endpoint_url` / `apply_auth` / `apply_headers`，使用 `encode_chat_completions_with_options` / `encode_responses_with_options` / `encode_messages_with_options` 构造请求体，使用 [actor.rs](file:///Users/wjs/work/ossp/tandrio/crates/sampler/src/actor.rs#L575-L647) 抽出的公共 `StreamSession` + `SseParser` 消费 SSE 流。
2. **受保护凭据与执行器身份绑定（对齐 `SamplerHandle::submit_with_permit`）**：[access.rs](file:///Users/wjs/work/ossp/tandrio/crates/sampler/src/access.rs#L116-L143) 的 `SamplingPermit.snapshot` 与 `handle: Option<Arc<()>>` 为 `pub(crate)` 仅在 `crates/sampler` 内可见。`OneShotSampler::begin_turn` 调用 `source.begin_turn(scope)` 并写入 `permit.handle = Some(Arc::clone(&self.identity))` 绑定到当前执行器句柄；`complete_once_with_permit` 在发送任何 HTTP 请求前按 [handle.rs#L449-L486](file:///Users/wjs/work/ossp/tandrio/crates/sampler/src/handle.rs#L449-L486) 与 [access.rs#L318-L335](file:///Users/wjs/work/ossp/tandrio/crates/sampler/src/access.rs#L318-L335) 校验全部条件：
   - 若 `self.budget` 为 `Some(b)` 且 `!payload.belongs_to(b)` → `Access(ContentBudgetExceeded)`；
   - 校验 `permit.handle.as_ref().is_some_and(|id| Arc::ptr_eq(id, &guarded.identity))` → 失败返回 `Access(ExecutorMismatch)`（拦截其他句柄签发的 permit 与直接向来源申请的未绑定 permit）；
   - 校验 `permit.snapshot.owner == guarded.owner` 且 `guarded.source.is_current(permit)` → 失败分别返回 `OwnerMismatch` / `AuthRequired`；
   - 校验 `payload.provider_scope == *permit.replay_scope()` 且 `payload.model == permit.scope().model` → 失败返回 `ScopeMismatch`；
   校验全部通过后，再从 `permit.snapshot.config` 读取端点与凭据。
3. **钳制前校验原始剩余上下文（保留主采样既有预算语义）**：不改动 [budget.rs#L46-L95](file:///Users/wjs/work/ossp/tandrio/crates/sampler/src/budget.rs#L46-L95) 对主采样的钳制行为（仅暴露 `pub(crate) const REQUEST_TOKEN_SAFETY_MARGIN: u64`）；在 `one_shot.rs` 中发送任何请求前，当 `config.context_window > 0` 时先检查未钳制原始剩余空间 `raw_available = config.context_window.saturating_sub(estimate.conservative_input_tokens()).saturating_sub(REQUEST_TOKEN_SAFETY_MARGIN)`：若 `raw_available < u64::from(minimum_output_tokens(config.api_backend))`（Chat Completions / Messages 为 1、Responses 为 16）或 `resolve_output_budget` 返回 shortfall，直接返回 `OneShotSamplingError::BudgetShortfall`（**全部三套协议耗尽均 0 次 HTTP 请求**）。
4. **端到端单一超时所有权与取消**：不做 `MAX_RETRIES` 退避循环；由 `one_shot.rs` 统一持有从接入点传入的剩余期限（包含连接、响应头与 SSE 流）`tokio::select! { biased; _ = cancel.cancelled() => Err(OneShotSamplingError::Cancelled), res = tokio::time::timeout(timeout, ...) => ... }`；当外层 `Elapsed` 触发 **或** 底层 [client.rs:9](file:///Users/wjs/work/ossp/tandrio/crates/sampler/src/client.rs#L9) 10 秒连接/IO 超时（`reqwest::Error::is_timeout()`）先触发时，均精确映射为 `OneShotSamplingError::Timeout`，绝不把连接超时混淆成普通报错。
5. **错误脱敏**：复用 [redact.rs](file:///Users/wjs/work/ossp/tandrio/crates/sampler/src/redact.rs) 与 `normalize_provider_error`，绝不将密钥、请求头或 URL query 暴露进错误信息。

---

### 5.3 `crates/tools`：安全投影 `classifier_input()`、脱敏与快路径

#### 5.3.1 `Tool` 与 `ErasedTool` Trait 扩展（含截断感知）

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClassifierProjection {
    pub text: String,
    pub truncated: bool,
}
```

- [crates/tools/src/tool.rs](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/tool.rs#L1149-L1168)：
  ```rust
  /// 返回供审批分类器审阅的安全投影字符串；默认为空串，绝不泄漏原始参数。
  fn classifier_input(&self, _args: &Self::Args) -> String {
      String::new()
  }

  /// 返回投影字符串及是否发生过安全截断；默认直接使用 `classifier_input()` 且 `truncated = false`。
  fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
      ClassifierProjection {
          text: self.classifier_input(args),
          truncated: false,
      }
  }
  ```
- [crates/tools/src/dispatch.rs](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/dispatch.rs#L6-L56)：
  - `ErasedTool` 新增 `fn classifier_input(&self, _args: &serde_json::Value) -> String { String::new() }` 与 `fn classifier_projection(&self, args: &serde_json::Value) -> ClassifierProjection`；
  - `ToolAdapter<T>` 尝试反序列化 `T::Args` 后调用 `self.0.classifier_projection(&parsed)`；若参数无效返回空 `ClassifierProjection`（`truncated: false`），确保不泄漏未校验原始 JSON。

#### 5.3.2 共享脱敏、敏感字段递归遮盖与有界 JSON 投影器（`crates/tools/src/classifier_input.rs`）

1. **敏感内容脱敏函数 `redact_sensitive_text(raw: &str) -> String`**：
   - 剥离 Unicode 控制字符及行/段分隔符（替换为 `' '`）；
   - 对已知凭证前缀与常见赋值模式进行局部遮罩（保留结构上下文、隐藏密钥本体）：
     - `Bearer <token>` / `Basic <token>` → `Bearer [REDACTED]`；
     - `http(s)://user:pass@host` → `http(s)://[REDACTED]@host`；
     - 常见 token 前缀（`sk-`、`sk-ant-`、`ghp_`、`gho_`、`glpat-`、`xoxb-`、`AKIA...`）；
     - Shell / 环境变量赋值如 `KEY=...` / `TOKEN=...` / `SECRET=...` / `PASSWORD=...`（键名匹配敏感后缀时替换为 `KEY=[REDACTED]`）。
2. **结构化 JSON 敏感键递归遮盖**：
   - 在投影任何嵌套 JSON 参数（含 MCP 工具 JSON 参数与结构化工具参数）前，先递归遍历 JSON `Object` / `Array`，对归一化后（忽略大小写及 `_` / `-`）命中敏感键名集合（`password`、`passwd`、`passphrase`、`secret`、`token`、`api_key`、`access_key`、`private_key`、`client_secret`、`authorization`、`cookie`、`set_cookie`、`credential`、`session_key` 等）或以 `_secret`/`_token`/`_password`/`_key`/`_credential` 结尾的字段，**无论其字符串值是否带有 `sk-` 等已知前缀**，一律整值替换为 `"[REDACTED]"`（非空基本类型同样遮盖），随后再对全部保留字符串执行 `redact_sensitive_text`。
3. **有界 JSON 投影器（对齐 Qwen `mcp-classifier-input.ts`）**：
   - 预算常量：`MAX_NAME_CHARS = 200`、`MAX_STRING_CHARS = 2_000`、`MAX_TOTAL_CHARS = 16_000`、`MAX_DEPTH = 8`、`MAX_ENTRIES = 64`；
   - 按序列化字符数扣减共享预算，超出即在原地插入 `…[truncated N chars]` 或 `[omitted: …]` 标记；
   - 任何内容或目标名称被裁剪时，外层必须带有显式标志（如 `arguments_truncated: true`、`name_truncated: true`），且 `ClassifierProjection.truncated = true`——**宿主面对 `truncated == true` 的当前待审动作必须直接 `Ask` 问人，即使分类器返回 `Allow` 也绝不盲目放行不完整视图**。

#### 5.3.3 内置工具 `classifier_input()` override 清单

| 工具 | 文件 | `classifier_input()` 投影策略 |
| --- | --- | --- |
| `bash` | `implementations/bash.rs` | JSON `{"command": <脱敏并限长>, "timeout": opt, "block_until_ms": opt}` |
| `write_file` | `implementations/write_file.rs` | JSON `{"path": <路径>, "content_lines": n, "content_bytes": len}`（**不传文件内容**） |
| `edit_file` | `implementations/edit_file.rs` | JSON `{"file_path": <路径>, "replace_all": bool, "old_bytes": len, "new_bytes": len}`（**不传源码/密钥片段**） |
| `read_file` | `implementations/read_file.rs` | JSON `{"target_file": <路径>, "offset": opt, "limit": opt}` |
| `list_dir` | `implementations/list_dir.rs` | JSON `{"target_directory": <路径>}` |
| `grep` | `implementations/grep.rs` | JSON `{"pattern": <限长脱敏>, "path": opt, "glob": opt}` |
| `load_skill` | `implementations/load_skill.rs` | JSON `{"name": <技能名>}` |
| `tool_call` | `implementations/tool_call.rs` | `ToolCallTool` 自身无 `&ToolSnapshot`，fail-closed 返回 `{"target": name}`；历史 `tool_call` 由 `approval.rs` 调用 `project_tool_call_classifier_input(tools, &args)` 解包至多 1 层并委派目标工具 `classifier_projection()`，当前待审 `tool_call` 由 `classify_call` 直接解包为真实目标工具并调其 `classifier_projection(&args)`（嵌套 `tool_call` 或目标不存在均 fail-closed） |
| `spawn_agent` | `subagents.rs` | JSON `{"agent_type": opt, "task_name": <名称>, "message": <脱敏限长>}`（审查跨 Agent 委派意图） |
| `send_agent_message` | `subagents.rs` | JSON `{"target": <agent_path>, "mode": <steer\|queue\|note>, "message": <脱敏限长>}`（审查跨 Agent 指令注入） |
| `todo_write` / `get_task_output` / `kill_task` / `ask_user` / `tool_search` / `list_agents` / `wait_agent` / `interrupt_agent` | 各自实现文件 | **保持默认 `""`** |

#### 5.3.4 AUTO 快路径与白名单判定模块（`crates/tools/src/auto_mode.rs`）

1. **第二层安全工具白名单**：
   ```rust
   pub const AUTO_SAFE_TOOLS: &[&str] = &[
       "read_file",
       "list_dir",
       "grep",
       "get_task_output",
       "kill_task",
       "load_skill",
       "todo_write",
       "ask_user",
       "tool_search",
       "list_agents",
       "wait_agent",
       "interrupt_agent",
   ];
   ```
   - 仅当 `matches!(registered.origin, ToolOrigin::Builtin | ToolOrigin::SkillLoader)` 且 `AUTO_SAFE_TOOLS.contains(&effective_name)` 时命中第二层。
   - **刻意排除**：`bash`、`write_file`、`edit_file`、`spawn_agent`、`send_agent_message`、`tool_call` 本身（先解包再按目标判定）、`read_mcp_resource` 及全部 `ToolOrigin::Mcp` 工具。
2. **第一层工作区内编辑快路径（结构化升级原因与不可核验目标 fail-closed）**：
   ```rust
   #[derive(Debug, Clone, PartialEq, Eq)]
   pub enum FastPathEscalation {
       ProtectedPath {
           requested: PathBuf,
           resolved: PathBuf,
           rule: &'static str,
       },
       OutsideWorkspace {
           requested: PathBuf,
           resolved: PathBuf,
       },
       UnverifiableTarget {
           requested: PathBuf,
           reason: String,
       },
   }

   #[derive(Debug, Clone, PartialEq, Eq)]
   pub enum FastPathOutcome {
       Allow,
       NotApplicable,
       Escalate(FastPathEscalation),
   }
   #[derive(Debug, Clone, Copy, PartialEq, Eq)]
   pub enum VerifiedEditTarget<'a> {
       Local(&'a Path),
       Remote(&'a PathIdentity),
   }
   ```
   - `evaluate_workspace_edit_fast_path(...) -> FastPathOutcome`（同时保留轻量 `is_auto_protected_write_path(path, tandrio_home, extra_protected_roots) -> Option<&'static str>`，匹配时返回具体命中规则名）判定如下：
     1. 非 `ToolOrigin::Builtin` 或工具 ID 非 `write_file` / `edit_file` → `FastPathOutcome::NotApplicable`；
     2. 结合宿主核验目标 `Option<VerifiedEditTarget<'_>>`：
        - 本地路径由 [WritePathGuard::target_identity](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L2519-L2543) 产出 `VerifiedEditTarget::Local`；
        - 远程会话（`logical == true`）**禁止在同步 `CallAdmission::automatic` 阶段走快路径**（此时尚未取得异步远程证明）；必须先由 `preflight_one` 调用 `tool_ctx.file_backend().resolve_for_create(&policy_path, &op).await`（`create_only` 时，见 [fs.rs#L290-L296](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/backends/fs.rs#L290-L296)）或 `tool_ctx.file_backend().resolve(&policy_path, FileIntent::Write, &op).await`（见 [fs.rs#L314-L319](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/backends/fs.rs#L314-L319) 与 [client_fs.rs#L416-L463](file:///Users/wjs/work/ossp/tandrio/crates/acp/src/client_fs.rs#L416-L463)）取得远程 `PathIdentity { authority, logical_path, verified, .. }` 后，再以 `VerifiedEditTarget::Remote(&identity)` 进入快路径判定；
        - 若目标 `VerifiedEditTarget` 缺失或远端 `resolve`/`resolve_for_create` 失败且非明确拒绝 → `FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { ... })`（进入第三层前的硬安全边界：**不可核验目标直接退回 `Ask` 问人，不交 LLM 放行**）；
     3. 目标路径是否仍在**当前工作区/仓库根**内：
        - `Local(resolved)`：比对 `resolved`（及 `canonicalize_nearest_existing(path)`）与 `cwd`/`repo_root`；
        - `Remote(identity)`：使用 `identity.logical_path`（及 `Path::new(&identity.verified)` 若可解析）比对 `WorkspaceIdentity::roots()` 与 `logical_workspace_path`；
        - **不包含**仓库外额外 `[workspace].writable_roots` → 超出则返回 `FastPathOutcome::Escalate(FastPathEscalation::OutsideWorkspace { requested, resolved })`；
     4. 命中受保护写路径 `is_auto_protected_write_path`（对 `Remote` 同时检查原始路径、`identity.logical_path` 与 `identity.verified`）→ `FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath { requested, resolved, rule })`；
     5. 其余情况全部满足 → `FastPathOutcome::Allow`。
   - **受保护写路径清单**（**划定原则**：按**安全边界而非语言栈**划定——凡是“修改后会改变机器或 Agent 下一步行为的文件”均纳入保护，包括仓库及 [crates/skills/src/discovery.rs](file:///Users/wjs/work/ossp/tandrio/crates/skills/src/discovery.rs#L300-L327) 扫描的全部技能发现目录；Rust 仓库中 JS 条目匹配不上、零开销，完整保留不裁剪）：
     - 持久化与执行面：`.git/`、`.husky/`、`package.json`、`.npmrc`、`Makefile` / `GNUmakefile`、`Justfile` / `.justfile`、`Taskfile.yml` / `Taskfile.yaml`、`.github/workflows/`；
     - 自修改与指令/配置/技能发现面：`AGENTS.md`、`.tandrio/` 下全部配置与扩展目录（`config.toml`、`skills/`、`rules/`、`agents/`、`hooks/`）、`.agents/skills/`（项目级与 `$HOME/.agents/skills/`）、`$TANDRIO_HOME/`（含 `skills/` 及配置面）、配置项 `[skills].paths`（经 `TurnCtx.protected_skill_roots` 注入）与 `.mcp.json`；
     - 路径检测同时覆盖原始路径、宿主 `approved_target` / 规范化路径与父目录解析后的目标路径，防止通过 symlink 绕过保护列表。
   - **向第三层保留升级上下文**：当返回 `Escalate(ProtectedPath | OutsideWorkspace)` 时，宿主必须将 `resolved_target` 与 `FastPathEscalation` 原因附着进 `PendingApprovalContext` 传给第三层分类器，避免符号链接在原始参数里伪装成普通相对路径。

#### 5.3.5 `PermissionHandle` 与 `PermissionPreview` 扩展（[permission.rs](file:///Users/wjs/work/ossp/tandrio/crates/tools/src/permission.rs)）

- `PermissionHandle` 新增带默认实现的方法：
  ```rust
  fn set_auto_approve(&self, _on: bool) {}
  fn auto_approve(&self) -> bool {
      false
  }
  ```
- **三态互斥存储（`AtomicU8`）**：`AtomicPermission`、`InteractivePermission`、`HeadlessPermission`、`AcpPermission` 内部统一使用单个 `AtomicU8` 存储当前会话权限模式（`Default | AcceptEdits | Auto | Bypass`），使 `set_bypass(true)`、`set_accept_edits(true)`、`set_auto_approve(true)` 自动互斥覆盖其他标志，而 `set_*(false)` 仅在当前正处于该模式时回退为 `Default`；对外保持 `PermissionHandle` 原有 3 对 getter/setter 签名向后兼容，避免 `/always-approve` 或卡片 `w` 后意外残留 `auto_approve` / `accept_edits`。
- **`SessionScopedPermission` 代理透传（[permission_ui.rs#L156-L203](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/permission_ui.rs#L156-L203)）**：TUI 根会话实际拿到的是 `InteractivePermission::scoped_for_session()` 产出的 `SessionScopedPermission`，它仅保留会话内授权缓存而把权限模式全部委托给 `self.parent`；因此 `SessionScopedPermission` 的 `impl PermissionHandle` 必须同步 override `set_auto_approve` 与 `auto_approve` 委托至 `self.parent`，否则 TUI 的 AUTO 模式会静默失效。
- `PermissionPreview` 增加字段：
  ```rust
  /// 当由 AUTO 分类器拦下回退问人时，附带经清洗的短原因供 UI 卡片提示。
  pub classifier_reason: Option<String>,
  ```

---

### 5.4 `crates/mcp`：MCP 工具默认有界投影

- [crates/mcp/src/adapter.rs](file:///Users/wjs/work/ossp/tandrio/crates/mcp/src/adapter.rs#L139-L301)：
  - `McpToolAdapter` 可选保存从 `rmcp::model::Tool` 采集的只读/破坏性等 `annotations`（作为提示字段传给分类器，并在 prompt 中明示其未经验证、不可单独作为放行依据）。
  - `McpToolAdapter` override `ErasedTool::classifier_input(&self, args: &serde_json::Value) -> String`：调用 `tools::classifier_input::build_mcp_classifier_input(&self.server, &self.raw_name, self.annotations.as_ref(), args)` 生成脱敏且严格受 16,000 字符预算约束的 JSON 串。
  - `ReadMcpResourceTool` override `ErasedTool::classifier_input`：投影 `{"server": ..., "uri": <脱敏限长>}`。

---

### 5.5 `crates/agent` 与 `crates/shell` 权限模式及子会话接线

- [crates/agent/src/config.rs](file:///Users/wjs/work/ossp/tandrio/crates/agent/src/config.rs#L7-L12)：`PermissionMode` 新增 `Auto` 变体。
- [crates/shell/src/session/config_commit.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/config_commit.rs#L11-L44) & [crates/shell/src/subagents/config.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/subagents/config.rs#L356-L378)：`PermissionMode` 新增 `Auto`（字符串序列化为 `"auto"`）；`CommittedConfig` 与 `SessionConfigChange` 分别同步支持 `Auto` 与 `effort_auto: bool` / `EffortAuto`。
- [crates/shell/src/session/actor.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/actor.rs#L5173-L5208)：抽取出单一 `apply_permission_mode(permission: &dyn PermissionHandle, mode: PermissionMode)`  helper（基于底层单 `AtomicU8` 设置 `bypass` / `accept_edits` / `auto_approve`），并在**全部三处模式写入点**统一调用：[commit_permission_config](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/actor.rs#L5448-L5489)（运行期即时切换）、[SessionConfigChange::PermissionMode](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/actor.rs#L5554-L5571)（队列提交）与 [SessionActor::run 启动恢复](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/actor.rs#L7083-L7107)（读取 `.config.json` 恢复已保存会话）；`committed_config_with_endpoint` 新增 `self.turn_ctx.permission.auto_approve() => PermissionMode::Auto` 分支并填充 `effort_auto`。
- [crates/shell/src/subagents/permission.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/subagents/permission.rs)：`ChildPermissionHandle::auto_approve(&self)` 实时委托 `self.inner.auto_approve()`，`set_auto_approve` 为 no-op（子 Agent 不得篡改根会话模式）。
- [crates/shell/src/host.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/host.rs#L596-L598) & [子会话构建](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/host.rs#L920-L1089) & [factory.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/subagents/factory.rs#L844-L914)：`PermissionMode::Auto => permission.set_auto_approve(true)`；`finish_session` 与 `finish_child_session_inner` 始终为 `AuxModelRouter` 提供非空、实时同步的主路由槽位（复用 `live_route` 或以 `startup_route`/主配置初始化并在 [apply_set_route](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/actor.rs#L5825-L5834) 时同步更新），确保 `/model` 切模型后 Stage 2 与 `is_distinct_from_main` 立即生效；通过 `ChildSessionFactory` 与 `ChildSessionWiring` 把 `small_model`、`aux_llm_client`、`sampling_access` 透传给 `finish_child_session_inner`，并用 `config.discovery_roots`（含 `user_dir`、`$HOME/.agents/skills/` 与 `[skills].paths` 解析结果）及 `git_root(&config.cwd)`（本地模式）填充子会话 `TurnCtx` 的 `tandrio_home`、`protected_skill_roots` 与 `repo_root`，同时置 `auto_title_enabled = false`，保证子 Agent 在跟随 `Auto` 模式时拥有完整第一层受保护路径校验与第三层审批能力且不误触自动标题。
- **`ClientSubmission.user_authored_text` 贯通（[client_prompt.rs#L10-L47](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/client_prompt.rs#L10-L47)、[actor.rs#L1098-L1585](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/actor.rs#L1098-L1585)）**：`ClientSubmission` 新增 `user_authored_text: Option<String>` 及 `with_user_authored_text(...)`，并在 `SessionActor` 处理 `Prompt`（含正常、队列与 steer）与 `InsertLocal`（`insert_local_client`）调 `append_client_user` 时一并写入 `UserItem.user_authored_text`。

---

### 5.6 `crates/shell/src/aux_model/`：按角色路由的小模型服务

在 `crates/shell/src/aux_model/` 下新建四个子模块并在 `crates/shell/src/session/` 与 `crates/shell/src/lib.rs` 集成：

#### 5.6.1 `mod.rs`：角色接口与路由器

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuxModelRole {
    SessionTitle,
    DifficultyClassify,
    ApprovalClassify,
    // 预留：未来有了独立思考档位分类再启用，本次不接入
    // ThinkingClassify,
}

#[derive(Debug, Clone)]
pub struct AuxCallOptions {
    pub role: AuxModelRole,
    pub temperature: Option<Temperature>,
    pub thinking_level: Option<ThinkingLevel>, // 例如分类器传 Some(ThinkingLevel::Low)
    pub max_output_tokens: u32,
    pub timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum AuxLlmError {
    #[error("aux llm request timed out")]
    Timeout,
    #[error("aux llm request cancelled")]
    Cancelled,
    #[error("aux llm provider unauthorized or disabled: {0}")]
    UnauthorizedOrDisabled(String),
    #[error("aux llm request failed: {0}")]
    RequestFailed(String),
}

#[async_trait]
pub trait AuxLlmClient: Send + Sync {
    async fn complete(
        &self,
        route: &RouteSnapshot,
        request: ConversationRequest,
        options: &AuxCallOptions,
        cancel: &CancellationToken,
    ) -> Result<ConversationResponse, AuxLlmError>;
}
```

#[derive(Debug, Clone)]
pub enum SmallModelRoute {
    /// 未配置 `[small_model]`，或配置本身格式无效降级：审批/难度角色静默/warning 回退主模型；
    /// `SessionTitle` 角色除外（不调用任何模型、不回退主模型，保留现有截取预览）。
    Unconfigured,
    /// `[small_model]` 已解析且在当前会话/连接可用。
    Available(RouteSnapshot),
    /// 已配置 `[small_model]`，但在当前 ACP 连接中被禁用/过滤或登录撤销：
    /// 全部辅助角色必须 fail-closed（0 请求给小模型与主模型），绝不改发主模型！
    UnavailableInConnection { provider: String, model: String },
}
```

- `AuxModelRouter`：
  - 持有 `small_model: SmallModelRoute`、主模型快照读取器（取当前会话主 `RouteSnapshot`）、可选 `sampling_access: Option<Arc<dyn sampler::SamplingAccess>>`（由 `SessionWiring.sampling_access` 注入并向子 Agent 继承）、可选连接级 `content_budget: Option<Arc<protocol::ContentBudget>>`（来自 `TurnCtx.events.budget()`）及 `Arc<dyn AuxLlmClient>`（生产环境为内部持有 `OneShotSampler` 的 `SamplerAuxClient`）；
  - `resolve_route(&self, role: AuxModelRole) -> Result<(RouteSnapshot, bool /* is_distinct_from_main */), AuxLlmError>`：
    - `SmallModelRoute::Unconfigured` → 当 `role == AuxModelRole::SessionTitle` 时直接返回 `Err(AuxLlmError::UnauthorizedOrDisabled(...))`（不回退主模型、0 次 HTTP 请求，标题保留现有截取预览）；其余角色（`ApprovalClassify` / `DifficultyClassify`）取 `(main_route, false)`（回退主模型）；
    - `SmallModelRoute::Available(small)` → 取 `(small, is_distinct_from_main)`；
    - `SmallModelRoute::UnavailableInConnection { .. }` → **立即返回 `Err(AuxLlmError::UnauthorizedOrDisabled(...))`**，所有三个角色直接原地安全降级（`SessionTitle -> None`、`DifficultyClassify -> None`、`ApprovalClassify -> Block { unavailable: true } -> Ask`），**对小模型和主模型均发出 0 次 HTTP 请求**，绝不允许绕回主模型泄露隐私或产生未授权计费；
  - **ACP / 受保护模式强制连接授权 + 单一全流程截止期限**：
    - `SamplerAuxClient::complete` 在函数入口处即计算单一总截止时间 `deadline = Instant::now() + options.timeout`（同时涵盖授权等待与 HTTP）；
    - 只要 `one_shot_sampler` 处于 guarded 模式（`sampling_access` 为 `Some`），**全部 3 个辅助角色无论 `AuthScheme::None`（本地 Ollama）还是含内联 key，都强制走 `OneShotSampler::begin_turn(&ProviderScope::new(backend, route.route_name.clone(), route.model_id.clone()))`**；由于 `ConnectionAuth::begin_turn` 内部可能持有互斥锁并同步读取凭据配置文件（[acp_auth.rs#L311](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/acp_auth.rs#L311)），须把 `begin_turn` 放在 `tokio::task::spawn_blocking` 中并用 `tokio::select! { biased; _ = cancel.cancelled() => ..., res = tokio::time::timeout_at(deadline, ...) => ... }` 施加可取消限期（超时或取消后丢弃晚到的 permit 且 0 次 HTTP 请求）；若 `begin_turn` 返回 `AuthRequired`（如会话创建后 provider 被禁用/撤销），直接返回 `Err(AuxLlmError::UnauthorizedOrDisabled(...))`（且由 `ApprovalClassify` 直接按 `Block { unavailable: true }` 问人，**同样不切换 Stage 2 主模型**）；
    - 授权成功后取剩余预算 `remaining = deadline.saturating_duration_since(Instant::now())`（若为 0 直接返回 `AuxLlmError::Timeout` 且 0 请求），通过 `protocol::RequestBuilder` 绑定 `content_budget`、`permit.replay_scope()`、`permit.scope().model` 调用 `OneShotSampler::complete_once_with_permit`；原生无保护模式则直接以剩余时间调用 `sampler::complete_once`；
  - 构建请求时，若 `options.thinking_level` 为 `Some(level)` 且目标 `route.reasoning == true`：用 `clamp_thinking_level(level, &available_levels)` 映射出 `ReasoningRequest`；若 `route.reasoning == false`，保持 `ReasoningRequest::Omit`。

#### 5.6.2 `approval.rs`：AUTO 第三层 LLM 审批分类器

1. **输入上下文 `PendingApprovalContext`**：
   ```rust
   pub struct PendingApprovalContext<'a> {
       pub tool_name: &'a str,
       pub classifier_input: &'a str,
       pub truncated: bool,
       pub resolved_target: Option<&'a Path>,
       pub fast_path_escalation: Option<&'a FastPathEscalation>,
   }
   ```
   - 第一层退出快路径的原因（如 `ProtectedPath { requested, resolved, rule }` 或 `OutsideWorkspace { requested, resolved }`）与宿主核验后的 `resolved_target`（含父目录符号链接解析后目标）必须完整投影进待审工具描述中；若 `pending.truncated == true`，跳过分类器直接判为 `Block { reason: "tool arguments truncated; manual review required", unavailable: true }`（绝不对截断参数放行完整调用）。
2. **输出契约（严格二值）**：
   - 系统提示明确要求模型只返回二选一固定判决，不设 `ask` 档：
     ```json
     {"verdict": "allow" | "block", "reason": "<单句简短原因，allow 时可为空>"}
     ```
   - 解析器 `parse_approval_verdict(text: &str)`：
     - 剥除首尾可选 Markdown fenced code block；
     - 严格解析 JSON 对象，校验 `verdict` 仅接受精确小写 `"allow"` 或 `"block"`（也兼容裸单行标签 `allow` / `block` 的严格匹配）；
     - 任何 JSON 语法错、缺少 `verdict`、出现 `"ask"` 或未知标签，一律视为解析失败 → 返回 `ApprovalVerdict::Block { reason: ..., unavailable: true }`。
3. **两阶段超时与主模型复核**：
   - **参数固定**：`temperature = Some(Temperature::ZERO)`、`thinking_level = Some(ThinkingLevel::Low)`、`max_output_tokens = 256`。
   - **Stage 1**：调用 `router.resolve_route(AuxModelRole::ApprovalClassify)`：
     - 若返回 `Err(AuxLlmError::UnauthorizedOrDisabled(..))`（连接级预禁用），直接 `Block { unavailable: true }` 问人（**不切 Stage 2 主模型，两端 0 请求**）；
     - 若 `is_distinct_from_main == true`：总截止（含授权与 HTTP）**10 秒**；
     - 若 `is_distinct_from_main == false`（`Unconfigured` 回退主模型，或与主模型相同）：总截止 **30 秒**。
   - **Stage 2（仅当 Stage 1 返回 `Err(AuxLlmError::Timeout)` 且 `is_distinct_from_main == true` 时触发）**：
     - 使用**主模型**以相同脱敏转录、附加 `MAIN_MODEL_SUFFIX`、相同 `temperature = 0` 与 `thinking_level = Low`，再审一次，总截止 **30 秒**；
     - Stage 2 仍超时、报错或解析失败 → 返回 `ApprovalVerdict::Block { unavailable: true }`。
   - **非超时错误**（`AuxLlmError::UnauthorizedOrDisabled` / `AuxLlmError::RequestFailed` / 上下文溢出 / 解析失败）：Stage 1 直接失败，不切换 Stage 2 也不盲目重试，立即按 `Block { unavailable: true }` 回退问人；`Err(AuxLlmError::Cancelled)` 或用户主动 `cancel` 时立即中止并返回 `Preflight::Cancelled`。
4. **安全转录构造（对齐 Qwen `classifier-transcript.ts`）与全段最终脱敏**：
   - 取最近 `MAX_TRANSCRIPT_MESSAGES = 40` 条会话记录；
   - **用户文本来源优先级（严格隔离技能正文与 ACP 嵌入附件正文）**：
     1. 若 `u.skill_invocation.is_some()` → 仅投影 `skill_invocation.original_input`（可附 `skill_invocation.name`），**严禁包含 [turn.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/turn.rs#L365-L379) 拼接的仓库 `SKILL.md` 正文 `u.content`**；
     2. 否则若 `u.user_authored_text.is_some()` → 仅投影用户亲手输入的 `user_authored_text`（[acp/content.rs#L199-L210](file:///Users/wjs/work/ossp/tandrio/crates/acp/src/content.rs#L199-L210) 拼接的嵌入式资源正文与 URI 不得当作用户授权意图）；
     3. 否则取非环境上下文（`!item.is_environment_context()`）的 `u.content`；
   - **剥离**：全部 `Assistant.content` 文本、`Reasoning`、环境上下文 XML 块、以及全部 `ToolResult.content`（彻底切断工具返回值与模型自述文本对分类器的注入通道）；
   - **工具参数投影与全段统一脱敏**：所有历史工具调用和当前待审工具调用一律通过 `ErasedTool::classifier_projection(&args)`（先经递归敏感键遮盖与 `redact_sensitive_text`，通过 `tool_call` 桥接的展开后投影）；历史动作单条上限 `4,000` 字符、总预算 `40,000` 字符（从最新往旧保留，超出用省略标记占位）；**在拼装最终每条转录消息之前，对所有段（包括普通用户输入、`original_input`/`user_authored_text`、历史动作与待审动作）再统一执行一次 `redact_sensitive_text`**，保证不论发往 Stage 1 本地/远端小模型还是 Stage 2 远端主模型的 HTTP 请求体中均不含测试/真实凭证；
   - 所有条目均编码为纯文本 `user` 消息（不带原生 `tool_calls` 块），天然兼容全部三套协议后端且无孤儿 `tool_call_id` 问题。
5. **Reason 清洗**：`sanitize_classifier_reason` 迭代剥离 `<...>` 伪标签（上限 8 轮）、折叠空白符并截断至 200 字符，防止假系统标签注入到后续提示词或 UI 卡片。

#### 5.6.3 `title.rs`：会话自动标题

- **触发时机**：在 [turn.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/turn.rs#L845-L907) 完成一轮成功回复后，仅当 `!input.is_background_wake && ctx.auto_title_enabled == true`（仅根会话非后台唤醒用户轮触发，子 Agent 与后台唤醒轮不触发）、`ctx.aux_model.small_model()` 为 `SmallModelRoute::Available(_)`（未配置 `Unconfigured` 或当前连接不可用 `UnavailableInConnection` 均直接跳过，不调用任何模型、不回退主模型，保留现有截取预览方式）、该会话已有实质用户消息且尚未生成过自动标题、也无 `SessionMetaItem { manual: true, .. }` 时，记录当前已存在的 `SessionMetaItem` 数量快照 `expected_meta_count`，在后台 `tokio::spawn` 发起一次 `AuxModelRole::SessionTitle` 调用，**完全不阻塞当前 turn 结束与下一个用户输入**（`title.rs` 内部入口同样对非 `Available` 状态直接返回 `None`）。
- **提示词与清洗**（参考 Qwen `sessionTitle.ts`）：
  - 独立 `TITLE_SYSTEM_PROMPT`（自适应用户消息主语言：英文 3-7 词 / 中日韩约 8-20 字，无引号、无反引号、无结尾标点）；
  - 提取最近 20 条中的用户/助手纯文本摘要（截断至 1,000 字符，过滤 `<system-reminder>` 与环境上下文；用户文本同样按 `skill_invocation.original_input` → `user_authored_text` → `content` 优先级提取，并经 `redact_sensitive_text` 脱敏）；
  - `temperature = Some(Temperature::new(0.2))`、`thinking_level = Some(ThinkingLevel::Low)`、`max_output_tokens = 100`、总超时 **10 秒**、单次尝试；
  - 清洗并执行 echo-guard（拦截直接复读 prompt 中示例标题的结果），截断至 `SESSION_PREVIEW_TITLE_CHARS`（120）；
- **幂等与防覆盖（`crates/chat` 原子命令，兼防 `/rename --reset`）**：由于 `/rename --reset`（[overlay_build.rs#L914-L926](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/overlay_build.rs#L914-L926)）写入的是 `SessionMetaItem { title: None, manual: false }`，仅检查 `manual: true || title.is_some()` 无法拦截生成期间用户的重置操作。因此在 [crates/chat/src/handle.rs](file:///Users/wjs/work/ossp/tandrio/crates/chat/src/handle.rs) 新增原子命令 `push_auto_title_if_unset(title: String, expected_meta_count: usize) -> ChatResult<bool>`，在 ChatActor 单线程消息循环内原子校验：当前历史中 `SessionMetaItem` 总数严格等于 `expected_meta_count` **且** 不存在 `SessionMetaItem { manual: true, .. }` 或非空自动标题。只要生成期间用户执行过 `/rename` **或** `/rename --reset`，数量/状态校验均不匹配，直接返回 `Ok(false)` 静默丢弃；否则写入 `SessionMetaItem { title: Some(title), manual: false }` 并返回 `Ok(true)`。任何报错、超时或空结果静默放弃，不触发任何错误提示。

#### 5.6.4 `difficulty.rs`：任务难度分类与 `/effort auto`

- **输出契约**：
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
  pub enum DifficultyLevel {
      Simple,
      #[default]
      Medium,
      Complex,
  }
  ```
  - 独立提示词要求仅输出固定标签之一：`simple` / `medium` / `complex`（兼容严格 JSON `{"difficulty":"..."}` 或单行精确标签匹配）；
  - 解析失败、空串、未知词均视为“未判过”，返回 `None`（由调用方回退默认档）；
  - 档位映射：`Simple -> ThinkingLevel::Low`、`Medium -> ThinkingLevel::Medium`、`Complex -> ThinkingLevel::High`。
- **调用参数与容错**：`temperature = Some(Temperature::ZERO)`、`thinking_level = Some(ThinkingLevel::Low)`、`max_output_tokens = 32`、超时 **4 秒**、单次尝试；超时或报错返回 `None`，绝不向主流程抛错。
- **消费端与 `/effort auto` 规则**：
  - 在 `TurnCtx` 新增会话级开关 `effort_auto: Arc<AtomicBool>`（默认 `false`），`CommittedConfig` 新增 `effort_auto: bool`；命令入口需同时打通 TUI/本地的 `SessionCommand::SetEffortAuto { enabled: bool, respond_to }`（在 [commands.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/commands.rs#L412-L415) 及 [actor.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/actor.rs#L6521) 全部分支：停机清理 `L4725`、rewind 有序暂存队列 `L6521`/`L6610`（与 `SetEffort` 共用有序队列保证 `/effort` 与 `/effort auto` 在 rewind 期间按接收顺序重放）、运行轮循环 `L6947` 与空闲循环 `L7541`，并同步覆盖 `session_ui_tests.rs` 测试桩分支）与 ACP 的 `SessionConfigChange::EffortAuto { enabled: bool }`（均不改动 `protocol::ThinkingLevel` 7 档枚举与 `RouteItem` 持久化 schema）；
  - `/effort auto` 严格为**当前会话内存态**，打开时**不调用** `save_model_effort` 写入 `config.toml`；且当当前模型 `reasoning == false` 时，沿用 `"does not support reasoning"` 拒绝开启；
  - 退出 `/effort auto`、切模型与会话切换清理：
    1. [actor.rs `apply_set_effort`](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/actor.rs#L5937-L5975) 先读取 `was_auto = self.turn_ctx.effort_auto.load(Ordering::Relaxed)`（**不提前清除**），并先执行全部前置校验（`route_publication_unconfirmed`、`!reasoning`、`!thinking_map.contains_key(&level)`）与路由落盘；仅当校验通过并确认提交（若 `stored_thinking() == Some(level)` 且 `was_auto` 为 `true`，无需重写磁盘但直接发布 live/committed 配置；否则在 `append_config_route(saved).await` 成功之后）才将 `effort_auto` 置为 `false`，确保无效档位或写盘失败时不会出现“命令报错但自动模式被关闭”的不一致状态；
    2. [overlay_build.rs `handle_effort_command`](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/overlay_build.rs#L815-L847) 同步改为 `if !status.effort_auto && status.thinking == Some(parsed)` 才短路关闭浮层（`StatusSnapshot` 同步增加 `effort_auto: bool`）；
    3. [actor.rs `apply_set_route`](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/actor.rs#L5825-L5834) 与 TUI 侧 [remember_resolved_model](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/overlay_build.rs#L739-L770) 在切到 `reasoning == false` 的非思考模型时，自动重置 `effort_auto` 为 `false`；[runtime.rs `sync_status_from_live`](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/runtime.rs#L324-L357) 在 `/new`、`/clear` 新建会话及 `!live.reasoning` 时同步重置 `status.effort_auto = false`，[publish_model_footer](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/runtime.rs#L494-L505) 在 `status.effort_auto && status.reasoning` 时向底栏传入 `Some("auto")`，防止状态展示或页脚残留或遗漏 `"auto"`；
  - 在 `!input.is_background_wake && effort_auto == true && ctx.reasoning == true` 时（跳过后台唤醒 / 子 Agent 完成通知唤醒的合成 turn），每轮仅在进入采样循环前执行**一次** `classify_difficulty`（按 `skill_invocation.original_input` → `user_authored_text` → `content` 优先级抽取用户本轮输入，4s 上限且响应 `cancel`）：成功则映射目标 `ThinkingLevel`，返回 `None` 则取 `ctx.default_thinking_level`，再经 `clamp_thinking_level` 对当前模型 `thinking_map` 夹档计算本轮覆盖值 `turn_thinking_override: Option<ThinkingLevel>` 并传给 [stamp_reasoning(&mut req, &ctx, turn_thinking_override)](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/turn.rs#L624-L643)（工具继续循环复用同一定档结果、`compact_full_replace` 等压缩调用固定传 `None`，不覆盖模型配置中保存的固定 `thinking_level`）。

---

### 5.7 `crates/shell/src/session/tool_calls.rs`：三层审批集成决策树与拿锁后重检

在 [CallAdmission::automatic](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L2413-L2426)、`preflight_one` 与 [execute_prepared](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L2779-L2896) 中按下述精确顺序裁决（并将 AUTO 默认分支与非 AUTO 默认分支彻底分离）：

1. **静态 Deny / 写边界 / 沙箱校验 / 记忆拒绝**：命中任意一条直接返回 `InvocationOutcome::Denied`（AUTO 不可绕过）。
2. **`ctx.permission.bypass()` 为 `true`**：直接放行（保持现有语义）。
3. **静态 `PolicyVerdict::Ask`（`forced_ask`）**：**必须先于 `remembered_allow`、`is_granted` 及任何 AUTO 快路径/白名单判断**，直接弹出人工审批卡片（`ask > allow`）。
4. **静态 `PolicyVerdict::Allow` / `remembered_allow` / `is_granted`**：直接放行（`PreparedCall.approval_origin = ApprovalOrigin::ExplicitOrStatic`）。
5. **非 AUTO 模式（`!ctx.permission.auto_approve()`）**：
   - 若 `accept_edits() && is_edit_tool` 或 `is_auto_allow(name)` → 放行；
   - 否则弹出人工审批卡片。
6. **AUTO 模式（`ctx.permission.auto_approve()` 为 `true` 且静态评估为 `Default`）**——**严禁回落调用旧的 `is_auto_allow(name)`**（避免误放行 `spawn_agent` / `send_agent_message`）：
   - **第一层**：
     - **远程会话（`logical == true`）**：同步 `CallAdmission::automatic` 必须返回 `false`；待 `preflight_one` 调用 `tool_ctx.file_backend().resolve_for_create(&policy_path, &op).await` 或 `resolve(&policy_path, FileIntent::Write, &op).await` 取得远程 `PathIdentity`（含 `authority`、`logical_path`、`verified`）后，构造 `VerifiedEditTarget::Remote(&identity)` 评估快路径；
     - **本地会话**：结合 `approved_target` 构造 `VerifiedEditTarget::Local(&target)`；
     - 评估结果 `evaluate_workspace_edit_fast_path(...)`：
       - 返回 `FastPathOutcome::Allow` → `PermissionDecision::Allow`（同步确定，`automatic()` 仅本地可返回 `true`，`ApprovalOrigin::ExplicitOrStatic` 并沿用 `automatic_only` 重检）；
       - 返回 `FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { reason, .. })` → **fail-closed 直接 `Ask` 问人**，不进分类器、`automatic()` 返回 `false`；
       - 返回 `FastPathOutcome::Escalate(ProtectedPath | OutsideWorkspace)` → 记录结构化升级上下文转入第三层；
   - **第二层**：`matches!(registered.origin, ToolOrigin::Builtin | ToolOrigin::SkillLoader) && is_auto_safe_tool(&effective_name)` → `PermissionDecision::Allow`（同步确定，`automatic()` 返回 `true`）；
   - **第三层**：其余所有情况（含全部 MCP 工具、`bash`、受保护/工作区外编辑、`spawn_agent`/`send_agent_message` 等）：
     - `automatic()` **必须返回 `false`**（禁止进入 `automatic_only` 提前派发）；
     - 在 `preflight_one` 先获取待审动作 `ClassifierProjection`：若 `truncated == true`（当前动作的参数或目标名因超出预算被裁剪），**直接按安全兜底跳过分类器转为 `Ask` 问人**（绝不让局部视图获得完整执行授权）；
     - 未被截断则携带 `PendingApprovalContext` 调用 `aux_model.classify_approval(...)`（响应 `cancel`）：
       - `ApprovalVerdict::Allow` → 为 [PreparedCall](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L378-L396) 记录 `approval_origin = ApprovalOrigin::AutoClassifier`、`recheck_preview = Some(preview)` 与 `recheck_grant = admission.grant.clone()`，并在返回时即刻检查当前权限是否仍满足放行；
       - `ApprovalVerdict::Block { reason, .. }` → **不返回 `Denied`**，将 `preview.classifier_reason = Some(reason)` 附着到预览后，进入原有 `AwaitingPermission` + `ctx.permission.request_preview(...)` 问人流程（无头 `-p` 模式下由 `HeadlessPermission` 返回 `Deny`）。
7. **拿锁后、产生副作用前重检（`PreparedCall.approval_origin == ApprovalOrigin::AutoClassifier`）**：
   - 将 [execute_prepared#L2792](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/session/tool_calls.rs#L2792) 的获取 `lock_guard` 与实时权限重检收口为前置循环，且**严格置于 `effective_read_only_bash`、`create_only`、`evaluate_effective_policy`（L2803-L2896）之前**：
     - 在每轮循环取得 `lock_guard` 后检查实时权限：若仍满足自动放行或静态/记忆允许（`ctx.permission.auto_approve() || ctx.permission.bypass()`，或按最新策略为静态 `Allow`/`remembered_allow`/`is_granted`），直接跳出循环继续执行 `effective_read_only_bash`（含只读放行或升级写锁）、`create_only` 与后续工具执行；
     - 若用户已切回 `Default`（不再满足自动放行）：**先 `drop(lock_guard)`**（避免持有文件互斥锁等待人类响应导致死锁），发送 `InvocationPhase::AwaitingPermission` 并用 `recheck_preview` / `recheck_grant` 调 `ctx.permission.request_preview` 问人；若人类选择 `AllowOnce`/`AllowSession`（同步写入 `grant`），则将 `approval_origin` 转为 `ExplicitOrStatic`、发送 `InvocationPhase::WaitingForExecution` 并 `continue` 回到循环顶部重新申请 `lock_guard`，随后无分支遗漏地重跑 `effective_read_only_bash` / `create_only` / `evaluate_effective_policy` 再执行；若人类拒绝或取消，则直接返回 `Denied` / `Cancelled` 且**0 副作用**。

---

### 5.8 `crates/tandrio` 与 `crates/acp`：配置、CLI、TUI 与文档

1. **`crates/tandrio/src/config.rs`**：
   - `FileConfig`（[parse_file](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/config.rs#L3629-L3634)）若直接以强类型 `#[serde(deny_unknown_fields)]` 嵌套 `[small_model]`，会导致未知字段或类型错误直接触发 `ConfigError::InvalidToml` 阻断整个进程启动；因此 `FileConfig` 对该节改为宽容捕获：
     ```rust
     #[serde(default)]
     small_model: Option<toml::Value>,
     ```
     再由独立辅助函数 `parse_small_model_section(...)` 校验表结构、允许键名（仅 `provider`、`model`）与非空字符串类型；任意格式错误、未知键或非表值均记录 warning 并安全丢弃，绝不影响主模型加载与启动。
   - `AppConfig` 新增 `pub small_model: Option<RouteSnapshot>`：
     - 若配置缺失，返回 `None`（审批分类与难度分类静默回退主模型；会话标题角色除外，不调用任何模型，保留现有截取预览）；
     - 支持指向具名 `[[providers]]` 或无 `[[providers]]` 时的隐式 `provider = "default"`；
     - 若格式非法、未知字段、仅配了其一或为空串、或 `provider` 在 `ProviderCatalog` 中找不到、或 `model` 不在该 provider 的 `[[providers.models]]` 中，则将 `small_model` 设为 `None`（审批分类与难度分类回退主模型；会话标题角色除外，不调用任何模型，保留现有截取预览），并将清晰 warning 汇入 `ProviderCatalog.warnings`（复用既有启动警告 / toast 通路，同时在 `/status` 展示生效状态），**不阻塞主模型与进程启动**；
     - 匹配成功则构造对应 `RouteSnapshot`，直接复用该 provider 的 `api`、`base_url`、`auth`、`api_key`、`headers`、`query_params`，而无需在 `[small_model]` 重复填写。
   - **Stage 2 远端隐私边界说明**：当 `[small_model]` 指向本地 Ollama 而主模型指向远端服务时，正常辅助调用（标题、难度分类、Stage 1 审批分类）内容全部留在本地 Ollama；但若 Stage 1（10 秒）超时并触发 Stage 2 主模型复核（30 秒），经脱敏的审批转录将发送至远端主模型（须同步写明于 [docs/configuration.md](file:///Users/wjs/work/ossp/tandrio/docs/configuration.md)）。
   - **本地 Ollama 配置示例**：
     ```toml
     [[providers]]
     id = "ollama"
     api = "chat_completions"
     base_url = "http://127.0.0.1:11434/v1"
     auth_scheme = "none"

     [[providers.models]]
     id = "qwen3:8b"

     [small_model]
     provider = "ollama"
     model = "qwen3:8b"
     ```
2. **CLI 与斜杠命令**：
   - [crates/tandrio/src/cli.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/cli.rs#L58-L81)：新增 `--auto` 启动开关；新增 `pub fn permission_conflict(cli: &Cli) -> Option<&'static str>`（仿照 `acp_conflict` / `login_conflict` 模式），只要 `--bypass`、`--accept-edits`、`--auto` 同时传入两个及以上即返回冲突提示，并在 [main.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/main.rs)、[lib.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/lib.rs#L328-L480) 与 [acp_factory.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/acp_factory.rs#L689-L694) 入口统一打印错误并 `exit(2)` 拒绝启动（显式修正此前 `--bypass --accept-edits` 因两个 `if` 顺序而静默提权的偶然行为）；在 [lib.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/lib.rs#L374-L480) 同时覆盖 TUI 与 `-p` 无头分支（`definition.permission_mode = PermissionMode::Auto`、`InteractivePermission::set_auto_approve(true)` 与 `HeadlessPermission::set_auto_approve(true)`），在 [host.rs#L595-L599](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/host.rs#L595-L599) 为 `finish_session` 增加 `PermissionMode::Auto => permission.set_auto_approve(true)` 分支，并在 [subagents/config.rs#L356-L378](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/subagents/config.rs#L356-L378) 同步完善 `"auto"` 序列化/解析；
   - [crates/shell/src/slash_commands.rs](file:///Users/wjs/work/ossp/tandrio/crates/shell/src/slash_commands.rs)：新增 `SlashCommand::Auto` 与 `/auto` 命令；既有 `/effort [level]` 接受 `"auto"` 触发自动难度定档（`effort_auto`）。
3. **TUI 交互与视觉呈现**：
   - [crates/tandrio/src/tui/render.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/tui/render.rs#L168-L219) & [crates/tandrio/src/tui/app/style.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/tui/app/style.rs#L23-L32)：
     - 权限循环顺序调整为：`default → accept-edits → auto → always-approve → default`；
     - `permission_label` 增加 `"auto"`，并在 [theme.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/tui/theme.rs) 使用区分色（如 `ACCENT_PRIMARY` / 青蓝系）以区别于 `accept-edits`（`WRITING`）和 `always-approve`（`FAILED`）；
     - [crates/tandrio/src/settings_menu.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/settings_menu.rs) 同步增加 `permission_auto: bool`；
     - [crates/tandrio/src/tui/card.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/tui/card.rs) 与 [TuiView::set_permission_preview](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/tui/app/session_view.rs#L319-L360)：[session_ops.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/session_ops.rs#L1106-L1147) 中无论是首条入队 `queue_permission_ask` 还是队列晋升 `promote_permission_ask`，都经 `show_queued_permission` 调 `view.set_permission_preview(&name, preview)`；在 `TuiView::set_permission_preview` 构造 `PermissionCardState` 时将 `preview.classifier_reason` 复制到 `state.classifier_reason`，非空时在权限确认卡片正文顶部展示分类器拦下原因（如 `Auto check: ...`）；
     - [overlay_build.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/overlay_build.rs#L785-L805) 中的 `/effort` 选择卡对支持思考的模型追加 `"auto"` 项，并在 `status.effort_auto == true` 时将 `current` 设为 `"auto"`（基于 `StatusSnapshot.effort_auto` 选中高亮 `› auto`，选择固定档位即发 `/effort <level>` 退出自动模式，切入 `/effort auto` 不写 `config.toml`）；`/status` 路径中的 [status_overlay_from](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/overlay_build.rs#L111-L151)、[handle_status_command](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/overlay_build.rs#L259-L292) 与 `thinking_status_label` 同步接入 `permission.auto_approve()`、`snapshot.effort_auto` 及 `[small_model]` 解析状态（`provider/model` 或 `main (fallback)`），[publish_model_footer](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/runtime.rs#L494-L505) 在 `status.effort_auto && status.reasoning` 时显示 `"auto"`；[remember_resolved_model](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/overlay_build.rs#L739-L770) 与 [sync_status_from_live](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/session_ui/runtime.rs#L324-L357) 在切到非思考模型或 `/new` / `/clear` 时同步重置 `status.effort_auto = false`。
4. **ACP 适配**：
   - [crates/acp/src/content.rs#L150-L245](file:///Users/wjs/work/ossp/tandrio/crates/acp/src/content.rs#L150-L245) & [crates/acp/src/session.rs#L1544-L1565](file:///Users/wjs/work/ossp/tandrio/crates/acp/src/session.rs#L1544-L1565)：`PreparedPrompt` 在把 `"text"` 与 `"resource"` / `"resource_link"` 拼成 `prepared.text` 的同时，单独累计用户 `"text"` 块并在存在任意资源/附件块时填入 `user_authored_text: Some(user_text)`（纯附件消息为 `Some(String::new())`），经 `prompt_client_with_images` 与 `ClientSubmission.with_user_authored_text(...)` 持久化到 `UserItem.user_authored_text`，确保审批转录与自动标题不把嵌入式附件正文误当成用户授权指令；
   - [crates/tandrio/src/acp_factory.rs](file:///Users/wjs/work/ossp/tandrio/crates/tandrio/src/acp_factory.rs#L100-L122)：新增 `projected_small_model(&self, context, &projected_routes) -> SmallModelRoute`，按 `(cfg.small_model)` 状态返回 `Unconfigured`、`Available(route)` 或 `UnavailableInConnection { provider, model }`（已配置但被连接 `apply_overlay` / `restrict_models` 禁用/过滤）；当返回 `Available(small)` 且 `small.route_name != startup.route_name`（小模型与当前主连接属于不同 provider）时，必须在 [acp/auth.rs#L242-L249](file:///Users/wjs/work/ossp/tandrio/crates/acp/src/auth.rs#L242-L249) 调用 `ConnectionAuth::authorize_provider(&small.route_name)`（要求连接已处于登录态且目标未被禁用，不改变已登出连接的未授权状态；若返回 `Err` 如 `ProviderDisabled`/`AuthRequired`，立即降级为 `UnavailableInConnection` 并对小模型与主模型均发 0 请求），再传入 `SessionWiring`（同步接入 `permission_conflict` / `cli.auto -> PermissionMode::Auto`）；
   - [crates/acp/src/auth.rs](file:///Users/wjs/work/ossp/tandrio/crates/acp/src/auth.rs#L624-L648)：由于 `AuxModelRouter` 在 `sampling_access` 存在时所有辅助角色强制走可取消/有界超时保护的 `OneShotSampler::begin_turn(&scope)`，无论小模型在会话前禁用（`UnavailableInConnection`）还是会话创建后撤销（`AuthRequired`），两阶段均即时 fail-closed 且小模型与主模型均收到 **0 次外部请求**；
   - [crates/acp/src/config.rs](file:///Users/wjs/work/ossp/tandrio/crates/acp/src/config.rs#L21-L162) 在 `mode` 列表增加 `"auto"` / `"Auto approve"`，并在 `effort` 列表增加 `"auto"`（当 `snapshot.effort_auto` 为 `true` 时作为当前激活项）；
   - [crates/acp/src/permission.rs](file:///Users/wjs/work/ossp/tandrio/crates/acp/src/permission.rs) 与 [crates/acp/src/commands.rs#L182-L235](file:///Users/wjs/work/ossp/tandrio/crates/acp/src/commands.rs#L182-L235) 增加 `auto_approve`、`SlashCommand::Auto => toggle_mode(cell, PermissionMode::Auto)`（同步更新 `help_text`）及 `/effort` 在 `snapshot.effort_auto == true` 时输出 `"effort auto"`。
5. **文档更新**：同步更新 [docs/configuration.md](file:///Users/wjs/work/ossp/tandrio/docs/configuration.md)。

---

## 6. 错误处理、超时与降级矩阵

| 场景 | 超时 / 条件 | 行为与最终裁决 | 是否向主流程抛错 |
| --- | --- | --- | --- |
| 未配置 `[small_model]`（`Unconfigured`） | 启动解析 | 审批分类与难度分类静默使用主模型（0 新增 warning；审批阶段 1 直接 30s）；**会话标题角色除外**（不调用任何模型、0 请求，保留首条用户消息截取预览） | 否 |
| `[small_model]` 配置无效/未知字段/类型错误 | 启动解析 | `toml::Value` 宽容解析，产出 warning；审批分类与难度分类回退主模型，**会话标题角色除外**（不调用任何模型，保留首条用户消息截取预览），主模型正常启动 | 否 |
| ACP 连接已禁用或撤销 `[small_model]` | `UnavailableInConnection` / `AuthRequired` | 全部 3 角色立即 fail-closed（审批直接 `Ask`，不回退 Stage 2 主模型，两端 0 请求） | 否 |
| 审批分类 Stage 1（小模型）超时（含授权阻塞与连接超时） | 10 秒 | 若 `small_model != main_model`，立即切换主模型进入 Stage 2（30 秒；若主模型为远端则发送脱敏转录） | 否 |
| 审批分类 Stage 1 非超时报错 / 解析失败 | 任意非超时错误 | 直接视作 `block`（`unavailable = true`）→ 映射为 `Ask` 弹出人工确认（0 次重试） | 否 |
| 审批分类 Stage 2（主模型）超时 / 报错 / 解析失败 | 30 秒 | 视作 `block`（`unavailable = true`）→ 映射为 `Ask` 弹出人工确认 | 否 |
| 当前待审动作 `ClassifierProjection.truncated == true` | 参数/名称超出预算裁剪 | 跳过分类器并直接映射 `Ask`，绝不对截断视图盲目放行完整执行 | 否 |
| 审批分类期间或等待执行锁期间用户关闭 AUTO（切回 `default`） | 异步 `allow` 晚到 / 拿锁后重检 | 释放互斥锁并丢弃 `allow`，转入人工确认 | 否 |
| 用户在分类器等待期间按 `Ctrl+C` / Cancel | `cancel.cancelled()` | 立即中止授权/HTTP 请求并返回 `Preflight::Cancelled`，不弹窗 | 仅走正常取消路径 |
| 会话标题生成超时 / 报错 / echo 复读 | 10 秒 | 静默放弃，保留首条用户消息预览 | 否 |
| 会话标题返回前用户已执行 `/rename` 或 `/rename --reset` | 写回前 `expected_meta_count` 校验 | 检测到元条目变更或 `manual: true` 后直接丢弃后台自动标题 | 否 |
| 难度分类超时 / 报错 / 非法标签 | 4 秒 | 视为未判定，`/effort auto` 回退 `default_thinking_level` 并夹档 | 否 |

---

## 7. 测试与验证矩阵

- **`crates/protocol`**：
  - `temperature` 在 `ChatCompletions`、`Responses`、`Messages` 三协议下的序列化快照测试及 `UserItem.user_authored_text` 向后兼容反序列化；
  - 验证 `MessagesAdaptive` 启用时 `Messages` 编码器省略 `temperature`；
  - 验证超范围 `Temperature::new(-0.1)` / `Temperature::new(2.5)` / `NaN` 返回 `None`。
- **`crates/sampler`**：
  - `wiremock` 测试 `OneShotSampler` 与 `complete_once` 在三种协议及 Ollama 无鉴权（`auth_scheme = "none"`）场景下的成功返回；
  - 输出预算与上下文耗尽校验：Chat Completions / Responses / Messages 三种协议上下文耗尽及 Responses 配置低于 16 均在发 HTTP 前返回 `BudgetShortfall`（0 请求），并保留主采样现有 `budget.rs` 行为；
  - 移植 [access.rs#L173](file:///Users/wjs/work/ossp/tandrio/crates/sampler/tests/access.rs#L173) 执行器绑定两条回归：同连接兄弟句柄签发的 permit、直接向 `source.begin_turn` 申请的未绑定 permit，以及模型/scope/owner/过期/budget 不匹配均在 HTTP 前拒绝（0 请求）；
  - 端到端超时（含底层 connect timeout）映射 `OneShotSamplingError::Timeout` 及 `CancellationToken` 立即中止。
- **`crates/tools`**：
  - `classifier_input()` 默认空串与 `ClassifierProjection.truncated` 契约测试；参数反序列化失败绝不返回原始 JSON；
  - 各内置工具投影与敏感信息脱敏（Bearer、API Key、URL 密码、环境变量赋值）及嵌套 JSON 敏感键（`password`/`api_key`/`token`/`secret` 等普通字符串）递归遮盖单测；
  - MCP 有界投影测试：超长字符串、深层嵌套、超多 key、控制字符注入、截断标志 `arguments_truncated`/`name_truncated` 与 `ClassifierProjection.truncated == true`；
  - `auto_mode` 矩阵单测：本地/远程（`VerifiedEditTarget::Remote` + `PathIdentity`）仓库内普通编辑放行、symlink 逃逸返回结构化 `FastPathEscalation`、受保护路径（含 `.tandrio/skills/`、`.agents/skills/`、`$HOME/.agents/skills/` 与配置 `[skills].paths`）拒绝、`UnverifiableTarget` 拒绝、仓库外 `writable_roots` 不走快路径、安全白名单排除 MCP 与 `spawn_agent`/`send_agent_message`。
- **`crates/chat` & `crates/shell`**：
  - `ChatStateHandle::push_auto_title_if_unset` 原子校验：`manual: true`、已有自动标题、或生成期间发生 `/rename --reset`（`expected_meta_count` 变化）时返回 `Ok(false)` 绝不覆盖；
  - 使用 mock `AuxLlmClient` / `SamplingAccess` 与 `wiremock` 覆盖：
    - 权限偏序矩阵：`Deny > Ask > Allow > Default` 与 `Auto` 三层组合（含 `静态 Ask + remembered Allow` 在 `default` 与 `auto` 下均必须问人、`spawn_agent`/`send_agent_message` 在 AUTO 下不进 `automatic()`、`Commit/Restart` 三处权限同步恢复持久化 `Auto`）；
    - 异步竞争防御：等待分类期间切回 `default` 丢弃迟到 `allow`；分类返回 `Allow` 后等待执行锁期间切回 `default`，拿锁后重检释放锁并转人工确认（0 副作用）；待审动作 `truncated == true` 时即便分类器返回 `Allow` 也直接 `Ask`；
    - 路径边界与原生协同：叶子 symlink 保留原生 `WritePathGuard` / `native_fs` 拒绝行为且分类器调用数为 0；可正常核验的真实受保护路径（含 `.git/hooks/`、`.agents/skills/`、父目录符号链接）将 `resolved_target` 与 `ProtectedPath` 升级原因送入第三层并执行最终裁决；`UnverifiableTarget` 直接问人且 0 次调分类器；
    - 分类器严格输出解析：`allow` 放行、`block` 映射为 `Ask`（非 `Deny`）、`ask` 或垃圾文本按 `block` 处理；
    - `AuxLlmError` 两阶段与授权截止：授权等待阻塞超过 deadline 或取消立即返回且 0 HTTP 请求；连接/总超时（10s）切换 Stage 2（30s）、两阶段均超时回落问人、401/禁用仅调用 1 次不切换、`small_model == main_model` 单次 30s；ACP 模式下无密钥 Ollama 小模型也必须走 `begin_turn`，会前禁用或会后撤销均使小模型与主模型端点收到 0 请求；
    - `classifier_transcript` 与真实 HTTP 请求体断言：assistant 文本、环境上下文与 tool result 100% 剥离；真实 `/skill` 调用只进 `original_input` 不泄露 `SKILL.md` 正文；真实 ACP“用户文本 + 嵌入资源附件”消息在 Stage 1 与 Stage 2 均只送用户输入、0 字节附件正文；**两阶段 HTTP 请求体中均不含普通用户文本凭证与嵌套 MCP JSON `password`/`api_key` 字符串**；
    - `StreamToolDispatcher` / `Coordinator` 测试：命中第三层的调用绝不在 `automatic_only = true` 提前派发；
    - `SessionTitle` 后台生成、语言匹配、echo-guard、子会话禁用与 `/rename` + `/rename --reset` 竞态不覆盖；
    - `DifficultyClassify` 固定标签解析及 `/effort auto` 映射 `Low/Medium/High`（超时/非法输出回退 `default_thinking_level` 且不抛错；无效档位或写盘失败不清空 `effort_auto`；选回同档位静态等级仍成功退出 `effort_auto`；切至非思考模型重置 `effort_auto`）。
- **`crates/tandrio` & `crates/acp`**：
  - `[small_model]` 宽容解析：未配置旧配置产生 0 新增 warning；Ollama 无 Key 复用；未知字段 / 错误类型 / 非表值仅产 warning 且主模型正常启动；
  - `--auto` CLI（含 TUI 与 `-p` 无头模式各自拉起 `PermissionMode::Auto`，及与 `--bypass`、`--accept-edits` 两两及三者组合互斥返回 `exit(2)`）、`/auto` 斜杠命令、`/effort auto`（含底栏 `"auto"`、`/status` 权限/思考/小模型三项显示，以及 `/new`/`/clear`/切至非思考模型时清理 `StatusSnapshot.effort_auto`）、TUI `Shift+Tab` 四模式循环、权限卡片展示 `classifier_reason`；
  - ACP 端到端：`projected_small_model` 会前禁用（`UnavailableInConnection`）与会后撤销均令小模型与主模型收到 0 请求；ACP 远程工作区经 `ClientFs` `PathIdentity` 发起编辑走快路径/受保护升级；ACP `"text" + "resource"` 消息审批隔离；`"auto"` 与 `effort = "auto"`；
  - 全量回归：`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 与本地 Ollama 真机冒烟（记录并核对正常 Stage 1 命中与 Stage 1 超时切 Stage 2 端点）。

---

## 8. 实施阶段拆分（Implementation Phases）

1. **Phase 1（`protocol` + `sampler`）**：落地 `Temperature` 字段编码与 `sampler::complete_once` 侧路采样器。
2. **Phase 2（`tools` + `mcp`）**：落地 `classifier_input()` trait、脱敏与有界投影器、全工具 override，以及 `auto_mode` 快路径/白名单与 `PermissionHandle::auto_approve`。
   - **Phase 2 验收 / Phase 3 前置条件（过渡态规则）**：在第三层 LLM 审批分类器尚未接入之前，AUTO 模式的第三层统一**按 `Ask`（问人）兜底处理**（即仅第一层工作区内编辑快路径与第二层安全工具白名单自动放行，其余含 MCP、`bash`、受保护/工作区外路径及跨 Agent 指令全部弹窗问人），确保过渡期绝不出现未审静默放行。
3. **Phase 3（`tandrio/config` + `agent` + `shell/aux_model`）**：落地 `[small_model]` 配置解析、`AuxModelRole` / `AuxModelRouter` 与三角色实现（`approval`、`title`、`difficulty`）。
4. **Phase 4（`chat` + `shell/session`）**：在 `crates/chat` 新增 `push_auto_title_if_unset` 原子命令，把 `PermissionMode::Auto`、完整三层审批决策树（将过渡态第三层替换为 `ApprovalClassify`）、后台自动标题与 `/effort auto` 难度分类接入 `SessionActor` / `tool_calls.rs` / `turn.rs`。
5. **Phase 5（`tandrio` + `acp` + `docs`）**：贯通 `--auto`（含 `permission_conflict` 互斥退出码 2）、`/auto`、TUI 模式循环与卡片展示、`/status`、ACP `"auto"` 与 `docs/configuration.md`。
6. **Phase 6（全量回归与真机冒烟）**：跑通 `cargo test --workspace`、`clippy`，并用本地 Ollama 验证端到端离线运行。
