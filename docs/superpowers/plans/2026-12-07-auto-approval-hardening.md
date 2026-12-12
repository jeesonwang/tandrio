# AUTO 安全边界与分类可靠性 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 先完成本地 Shell 路径权限映射，远程缺少必要证明时按分析不完整处理。保留危险／不透明操作单次确认和同路由阻止复审，结构化裁决通过小范围验证后再推广到全部协议与失败路径。

**Architecture:** Shell AST 产生有界语义证据，本地后端提供路径和延迟目标信息，权限层合并 Read／Edit 与 Bash 规则，session 在派发前复核已绑定状态。可信单次确认独立于普通授权。先用一条辅助采样链路验证原始终止证据与实际端点诊断，随后按通过条件扩展命名响应和严格参数解析，同一调用保留两次模型请求额度。

**Tech Stack:** Rust 2021、tree-sitter-bash、serde／serde_json、tokio、现有 reqwest／wiremock、tracing、Tandrio TUI 与 ACP v1／v2；不新增依赖。

**Spec:** [2026-12-07-auto-approval-hardening-design.md](../specs/2026-12-07-auto-approval-hardening-design.md)，以该文档 §11 的用户最终决定为准。

**Status:** 任务 0–3 已实施并通过验证，任务 1–3 已通过逐项及整体审查。任务 4–9 待实施。

## Global Constraints

- AUTO 危险操作与分析不完整调用必须一次受信宿主确认；任务文本、模型结果、静态宽泛 Allow、会话／记忆授权不能豁免。HumanOnly 与普通 Ask 分别满足，receipt 不创建普通授权；普通 Ask 和非 AUTO 的 bypass 语义不改。已知 Deny／硬写边界／真实沙箱要求所有模式继续执行。
- Shell 路径映射与延迟目标具体化先做本地，复用现有本地后端能力。本次不新增远程路径证明协议。远程路径或延迟目标需要证明而现有能力无法证明时，一律判分析不完整，AUTO 单次确认，已知 Deny 和硬边界仍优先，普通 Ask 独立求值。
- 先完成任务 0 的小范围验证。终止证据通道与端点诊断都通过后，才开始任务 1–3 的全协议和全失败路径推广。验证未通过时停止推广，记录结果并重新决策。
- 危险操作范围以 spec §6 为准。保留带检查的强推、带 `+` 前缀的 refspec、镜像推送、空源删除远端分支／标签及强制丢弃工作区的切换。`rebase`、`filter-branch`、`filter-repo` 暂不列入确定性危险操作范围，仍受既有静态规则和分类器约束，分析不完整门槛照常适用。
- 不透明性例外仅 `cargo check/build/test/fmt/clippy`、`go build/test/vet`、`npm/pnpm/yarn test`、`pytest`；AUTO 中仍必须分类，不将其升级为白名单，不声称隔离其内部文件访问。例外不豁免额外 Shell 启动代码；宿主继承环境、snapshot exports、后端环境可信性须进入分析和执行绑定。
- 首阶段 256 token；同路由 Block 复审、满足全部必要条件后的主模型回退均 4096 token。回退谓词为 `first_stage && context_headroom == Insufficient && (Timeout || ContextExceeded) && distinct_from_main`，受剩余额度／取消／可用性约束；单独超时、上下文 Unknown／Sufficient 不回退。首阶段独立小模型 10 秒，同模型首阶段、复审／回退 30 秒。每个待审调用全生命周期最多两次请求，传输零重试；第二次失败不能触发第三次升级。
- 三协议同阶段 schema 一致：First 仅 `verdict`、`reason` 两字段，出现任何值的 thinking 均是额外字段、响应无效，直接人工，不发起 Review／Main。Review／Main 为 `verdict`、`reason`、`thinking` 三字段，thinking 必须为清理后非空文本。各阶段均禁止额外／缺失／重复键；Allow reason 为空，Block reason 清理后非空。API 思考 Off，不新增 hints／thinking 配置。
- `thinking` 仅 `tandrio::approval_audit` debug 审计，脱敏／清理后最多 8000 字符并标记截断；不得进入 UI、ACP payload、转录或下一次模型请求。
- 三协议强制 `respond_approval`，禁并行；完整且唯一的调用及原始终止证据才有效。无文本降级、自动重发或能力探测；反复不兼容每次都有安全、可定位端点的 warning。
- 保留当前用户范围、历史脱敏、拒绝证据、ACP permit 身份及 ContentBudget 所有权。响应函数绝不进入真实工具注册／执行链。
- 解析解包深度最多 8，文件访问／分支候选合计最多 256；超过上限是不完整，不是截断后 Allow。延迟操作、具体化目标和本地路径核验也受同一有界工作量约束。远程路径不查宿主文件系统，opaque token 不能代替实际目标证明；递归范围判断不遍历整棵树。
- 当前工作树已有大量用户更改，执行前按 using-git-worktrees 选择隔离方式并确保未提交基线完整可用，不 reset／stash／丢弃用户修改；不要只在干净 HEAD 上实施而漏掉已批准的基线。未获提交授权时不提交；若获授权，只用 eval commit 命名空间选择自身改动。
- 修改公共接口前用 LSP references 列出全部直接调用方；graph 工具若仍不可用，源码作覆盖回退。计划文件清单不能代替实际引用查询。
- 每个任务先完成静态调查和全部关联 edits，再运行一次其聚焦验证；不在仍有计划内 edits 时反复启动 Cargo。测试变更针对用户可见输入／输出及权限副作用。只为本功能边界添加测试。
- 复用现有 target；同一时间一个 Cargo 进程，`--offline --message-format short`，不 release、不 cargo clean、不另建 target。命令 filter 返回零测试不算通过。最终 scoped Clippy 只跑一次，不跑整个 workspace 全套。

## Review Focus

1. 本地同调用改变符号链接／目标类型时须判旧证据失效。远程缺必要路径或类型证明时走分析不完整门槛，已知 Deny 优先。任务 4／5／8 覆盖。
2. 宿主 BASH_ENV／后端 Untrusted、审批中环境／规则／后端变化、HumanOnly 与精确 Ask 交集：执行范围必须完整，两个授权条件均满足，旧回执失效但模型额度不重置；任务 3／4／7／8 覆盖。
3. 合法工具参数却缺正常结束、Messages pause_turn、Value 解码抹掉重复键，均判响应无效。First 出现任意 `thinking` 也直接转人工。Review／Main 需清理后非空的 `thinking`，仅作审计。任务 2／3 覆盖线上请求与响应。
4. guarded 实际端点 B 与旧路由 A 不同。任务 0 先用普通 500 验证诊断记录 B，通过后任务 2／3 扩展到全部失败路径。纯 Timeout 仍不能触发 Main，除非已有规定的上下文不足证据。
5. 常规测试命令携带重定向／替换、强制 checkout／switch 藏于 wrapper、纯文本危险词、单次卡片收到 Always／快捷 bypass：分别应用真实语义和权限门槛；任务 4／6／7／8 覆盖。

---

## 文件结构与任务依赖

| 任务 | 新建职责单元 | 主要现有接入点 | 完成后的可独立验证结果 |
| --- | --- | --- | --- |
| 0 | 无独立长期分支 | 单一 Chat Completions 的 SSE、guarded one-shot、aux 诊断 | 原始终止证据、实际端点和既有 Text 行为通过，才开始推广 |
| 1 | 无 | protocol ToolChoice／三编码器／RequestBuilder | 命名工具选择及预算正确，Auto／None 不变 |
| 2 | `sampler/src/structured_response.rs` | one_shot、SSE、错误分类、config | 强制响应的完成证据、三类预算、实际端点身份 |
| 3 | `shell/src/aux_model/approval_response.rs` | approval、aux router、session 调用方与调用级 budget 生命周期 | 严格裁决、两次请求与跨重检共享额度，session 可独立编译验证 |
| 4 | `tools/src/shell_ast/access.rs`、`access_commands.rs` | 现有 AST／词法 helpers、环境证据类型 | 有界文件／命令／延迟目标证据，不调用文件系统 |
| 5 | `tools/src/shell_policy.rs` | rules、现有本地路径／类型能力、目标具体化 | 本地实际目标及范围求值，远程缺证明时分析不完整 |
| 6 | `tools/src/shell_ast/dangerous.rs` | 任务 4 的实际命令 walker | 语义危险检查及常规命令分类标志 |
| 7 | 无独立新约定 | tools permission、child wrapper、TUI、ACP | 类型化一次确认与真实宿主操作贯通 |
| 8 | `shell/src/session/shell_approval.rs` | CallAdmission／preflight／execute_prepared、Bash 状态 | 所有证据和授权优先级端到端生效 |
| 9 | 无 | 精确调用方测试、configuration 文档 | 跨宿主回归、实际审批表面和最终 scoped QA |

依赖：任务 0 验证通过 → 1 → 2 → 3。4 → 5、6、7。5＋6＋7＋3 → 8 → 9。任务 0 未通过时停止结构化裁决推广，任务 1–3 及依赖其产出的集成不得推进。7 消费任务 4 的危险／不完整原因类型，不能在 4 之前独立落地；4 完成后可与 5／6 并行。`tool_calls.rs` 由同一集成 owner 在任务 3 先迁移调用方／额度生命周期，在任务 8 再接入 Shell 证据；两个阶段顺序交接，不能并发修改。任务 3 的所有生产消费者必须在其验证前迁移，不等待任务 8 补编译。

## Task 0: 小范围验证终止证据与实际端点诊断

**Files:** 仅接触一条现有辅助采样链路所需的接入点，包括 `crates/protocol/src/conversation.rs` 与 Chat Completions 编码器、`crates/sampler/src/{one_shot,stream/chat_completions}.rs`、`crates/shell/src/aux_model/{mod,approval}.rs`，以及 `crates/shell/tests/aux_model.rs`。如共享层必须改动，只接入验证所需的信息，不迁移其余编码器和失败路径。

- [x] **0.1 固定验证范围。** 用现有 guarded access fixture 与本地 wiremock 走真实单协议请求。测试 `approval_evidence_slice_requires_original_chat_finish` 验证分片函数参数在 `finish_reason: tool_calls` 和 `[DONE]` 完整时可用，缺原始 finish_reason 时即使参数合规也不可用。
- [x] **0.2 验证真实端点诊断。** 测试 `approval_evidence_slice_preserves_actual_endpoint_on_500` 设置旧路由 A、实际 permit 端点 B。B 返回普通 HTTP 500 时，原错误类别和 B 的安全标识须穿过 one-shot 与 aux 层，到达真实审批诊断日志。通过 scoped subscriber 检查日志，敏感地址成分及服务端正文不得出现。
- [x] **0.3 接入最小实现并验证。** 只实现上述切片，在共享归一化前取终止证据，在实际端点确定后携带安全标识。增加 `approval_evidence_slice_preserves_text_behavior`，检查普通 Text 辅助请求线上行为。其余协议和失败路径留给任务 1–3。临时验证不得启用部分生产 AUTO 路径，也不增设运行时开关。通过后沿用已验证接入点，避免保留第二套实现。运行 `cargo test --offline -p shell --test aux_model --features test-support --message-format short approval_evidence_slice`，确认三项测试均实际运行并通过。
- [x] **0.4 根据证据决定是否推广。** 记录命令、执行的用例及结果。三项全通过才开始任务 1–3。任一验证未通过，记录失败场景和实际表现，停止扩展到其他协议与失败路径，重新决定证据获取或端点传递方案后再推进。

### 任务 0 实测记录

- 基线执行三项用例，普通 Text 通过。缺少 `finish_reason` 的响应被接受，实际端点返回 HTTP 500 时审批诊断缺少安全端点标识，两项按预期失败。
- 接入后原始 `finish_reason: tool_calls` 和 `[DONE]` 齐全的分片调用通过，缺任一终止证据或只收到旧式 `function_call` 终止均不可用。guarded HTTP 500 的 warning 保留 API 错误类别和实际端点 B 的安全标识，未暴露地址路径、查询参数或服务端正文。普通 Text 的线上格式和返回值通过验证。
- 聚焦命令实际运行 3 项，全部通过。直接回归共 178 项，全部通过。试点入口由测试显式构造命名请求，生产 AUTO 尚未接入。任务 0 当时已满足推广前置条件。

```sh
cargo test --offline -p shell --test aux_model --features test-support --message-format short approval_evidence_slice
cargo test --offline -p protocol -p sampler -p shell --features shell/test-support --test chat_completions --test messages --test responses --test chat_completions_sse --test one_shot --test aux_model --message-format short --quiet
```

## Task 1: 三协议命名响应工具与请求预算

任务 0 的终止证据、端点诊断和 Text 回归全部通过后开始本任务。

**Files:**
- Modify: `crates/protocol/src/conversation.rs`、`conversation/{chat_completions,responses,messages}.rs`、`request_payload.rs`。
- Modify: `crates/sampler/src/budget.rs`（命名选择的估算）。
- Test: `crates/protocol/tests/{chat_completions,responses,messages}.rs`，现有 RequestPayload 单元测试及 sampler budget 单元测试。

**Interfaces:**
- `ToolChoice` 从 Copy 改为 Clone，新增 `Named(String)`；保留 Auto／None。所有使用其值的匹配须迁移，不加别名或保留双轨实现。
- `ConversationRequest::validate_tool_choice(&self) -> Result<(), ProviderStateError>`；新增精确错误 `InvalidToolChoice { reason: &'static str }`，不输出任意名称或原始参数。
- `RequestBuilder::set_tool_choice(&mut self, choice: &ToolChoice) -> Result<(), BudgetExceeded>`；命名字符串按所有权预付／退还容量。`request_bytes`、独立复制、原生／guarded 归一化都包含它。

- [x] **1.1 添加 wire 与预算边界断言。** 每个协议构造唯一 ToolSpec、Named("respond_approval")，断言 spec §8.2 的精确 JSON 和禁并行字段。空 tools、缺少指定名称、重复声明同名工具发出前失败。Auto／None 继续现有快照；Named 的内存不足不能分配后忽略失败，复制后 claim 随请求释放。
- [x] **1.2 实现命名选择与引用迁移。** 三编码器在写 body 前统一校验；Named 时工具必须存在、并行 false，即使 endpoint 缺省配置相反也不能把 named 请求变回并行。不加 response_format provider 配置。预算估算包含工具声明和命名选择，不重复序列化同一 payload。
- [x] **1.3 一次验证。** `cargo test --offline -p protocol --test chat_completions --test responses --test messages --message-format short`；`cargo test --offline -p protocol --lib request_payload --message-format short`；`cargo test --offline -p sampler --lib budget:: --message-format short`。观察新增与原有行为测试实际运行且通过。

## Task 2: 一次性采样的严格完成证据、预算分类和端点来源

复用任务 0 通过验证的接入点，将终止证据与实际端点身份推广到全部协议和全部适用失败路径。

**Files:**
- Create: `crates/sampler/src/structured_response.rs`。
- Modify: `crates/sampler/src/{lib,one_shot,actor,config,events}.rs`，`stream/{mod,chat_completions,responses,messages}.rs`。
- Modify callers: `crates/shell/src/aux_model/{mod,approval,title,difficulty}.rs`（本任务迁移返回与错误类型，任务 3 改裁决政策）。
- Test: `crates/sampler/tests/one_shot.rs`、`tests/{chat_completions_sse,responses_sse,messages_sse}.rs`，`crates/shell/tests/{aux_model,auto_approval_e2e}.rs` 的直接调用方／AuxLlmClient fixtures。

**Interfaces:**
- `SamplingEndpointIdentity { provider_id: String, model: String, backend: ApiBackend, origin: String, endpoint_id: String }`：Debug 只包含安全字段；从**实际 permit/native config 构造的最终 endpoint_url**得到，不从旧 RouteSnapshot 猜测。origin 已脱敏，endpoint_id 为有效地址 SHA-256 前 16 hex，不保留 URL userinfo／路径／query 正文。
- `OneShotCompletion { response: ConversationResponse, endpoint: Option<SamplingEndpointIdentity> }`；`complete_once`、`complete_once_native`、`complete_once_with_permit` clean cutover 返回 `Result<OneShotCompletion, OneShotFailure>`。Named 成功必须带实际 endpoint；Text 为 None，不为标题／难度计算无用身份。只影响 one-shot API，不改普通主采样事件；全部 caller／fixtures 同步迁移。
- 保留错误类别 enum `OneShotSamplingError`，删除歧义 `BudgetShortfall`，新增 `ContextHeadroom { available: u32, minimum: u32 }`、`OutputLimit { available: u32, minimum: u32 }`、`ContentBudget { bytes: usize }`；已有 Sampling／Access／Timeout／Cancelled 类别保留。`StructuredResponse { failure: StructuredResponseFailure }` 的固定 failure enum 为 ExplicitUnsupported／ContractViolation／IncompleteTermination，不包含服务端正文。
- `ContextHeadroomEvidence { Unknown, Sufficient, Insufficient }`；`OneShotFailure { error: OneShotSamplingError, endpoint: Option<SamplingEndpointIdentity>, context_headroom: ContextHeadroomEvidence }`。这是全部 one-shot 失败的统一信封，不把普通 API 错误伪装成 StructuredResponse。Named 在实际 config／permit 的最终 endpoint_url 确定后，任何 HTTP／流／超时／鉴权失败都保留同一安全 endpoint；之前的本地失败为 None。Insufficient 仅由实际请求预算检查或 provider 明确上下文错误产生；Timeout 本身不生成该证据。所有 Debug／Display 遵循现有脱敏。
- `AuxLlmFailure { error: AuxLlmError, endpoint: Option<SamplingEndpointIdentity>, context_headroom: ContextHeadroomEvidence }`；AuxLlmError 同步拆分三类预算及结构化失败。`AuxLlmClient::complete`／`AuxModelRouter::complete_on_route` 返回 `Result<OneShotCompletion, AuxLlmFailure>`，outer `complete` 返回 `Result<(OneShotCompletion, bool), AuxLlmFailure>`；`resolve_route` 等纯本地 API 仍返回 AuxLlmError，在调用边界封装为 endpoint None／证据 Unknown。`map_one_shot_error` 保留信封上下文，不先丢成字符串。title／difficulty 解包 `.response`／`.error`，approval 暂按旧政策消费到任务 3；无兼容 alias。
- Named 成功缺 endpoint 是本地契约失败，不能从旧路由补造；一般失败 endpoint 为 None 必须标记 endpoint_unknown。Text 请求的失败仍保留类别，但 endpoint 为 None，不新增无用诊断身份计算。
- `StructuredResponseGuard::new(backend: ApiBackend, name: &str)`、`observe(&mut self, event: &ParsedSseEvent) -> Result<(), StructuredResponseFailure>`、`finish(self) -> Result<(), StructuredResponseFailure>`；只对 Named 的 one-shot 启用，借用事件文本，不保留完整 SSE 副本。

- [x] **2.1 添加 raw termination 与预算反例。** 三协议各有合法分片响应；Chat 合法参数＋无 finish_reason／仅 DONE 失败；Messages pause_turn／end_turn／缺 block_stop／缺 stop_reason 失败；Responses incomplete／failed／无 completed／未结束的函数项失败。工具参数虽合法但 token 截断、refusal、budget abort 不成功。Auto 的旧兼容测试仍通过。
- [x] **2.2 在信息丢失前收集证据。** Guard 位于 raw SSE → StreamSession 归一化之前，Named 完成时先验证，再产生 OneShotCompletion。Chat 要求选定 choice 的 tool_calls finish＋DONE；Messages 要求 tool_use stop＋所有目标 block close＋message_stop；Responses 要求目标 response completed／status completed＋对应项／参数结束。检测事件身份冲突和完成前额外工具；不靠最后被改写的 StopReason。
- [x] **2.3 拒绝原始重复键。** Named 对每个 JSON SSE event 做有界重复键校验，再交现有 Value 解码；处理 Messages 初始 tool_use.input 对象的重复键，不能仅验证字符串参数。函数参数字符串的重复键由任务 3 再校验。JSON `[DONE]` 哨兵不按对象解析。非 Named 不增加这一工作，parser／临时计数仍遵循 ContentBudget。
- [x] **2.4 拆分预算并生成请求证据。** 先检查已知内存准入／有效输出配置最低值，再检查实际 config／permit 的上下文；Responses 最小输出 16，其他 1。OutputLimit／ContextHeadroom 的前置失败均 0 HTTP；内存构造／SSE／retained 拒绝均 ContentBudget。上下文未知不冒充充足或不足；本地低于协议最小输出或 provider 明确上下文溢出才 Insufficient；已发现不足立即返回 ContextHeadroom，不发送 HTTP 等超时。MaxTokens 不改类为上下文错误，有效输出不超过端点配置上限，普通主采样政策不改。
- [x] **2.5 全失败保留 actual endpoint。** 仅明确 code／param 指向 tools／tool_choice unsupported 才 ExplicitUnsupported，普通 4xx／500 仍保留原错误类别。Named 在实际 permit/native endpoint_url 确定时构造身份，后续 Auth／Api／Transport／Timeout／StructuredResponse 都封装进 OneShotFailure 并保留身份；之前失败为 None。guarded 的旧路由 A／实际端点 B，分别返回 500、传输中断、超时，均断言 B 的安全身份且不泄漏原文；本地端点未知不补成 A。HTTP／redirect 保持现有鉴权与同源限制。
- [x] **2.6 完成 AuxLlmClient 全部直接消费者返回／错误迁移。** 成功／失败信封及上下文证据全程保留；title／difficulty、普通 one-shot 行为不变，所有错误匹配迁移 `.error`，fixtures 仅 Named 携带真实 fixture 的安全 endpoint。网络测试证明来源为 permit；不伪造终止证据，不保留双轨 API。
- [x] **2.7 一次验证。** `cargo test --offline -p sampler --test one_shot --test chat_completions_sse --test responses_sse --test messages_sse --message-format short`；`cargo test --offline -p shell --test aux_model --test auto_approval_e2e --features test-support --message-format short`。若引用查询发现其他 one-shot 直接调用方，仅追加其测试文件，不扩大到全 workspace。

## Task 3: 分阶段严格裁决、两次请求状态机、审计与端点诊断

**Files:**
- Create: `crates/shell/src/aux_model/approval_response.rs`。
- Modify: `crates/shell/src/aux_model/{mod,approval,title,difficulty}.rs`。
- Modify: `crates/shell/src/session/tool_calls.rs`（本任务完成真实调用方、阶段引用和调用级额度所有权迁移，任务 8 顺序接入 Shell 证据）。
- Modify Test: `crates/shell/tests/{aux_model,auto_approval_e2e}.rs` 内已有 AuxLlmClient 实现／approval response factories；不改 title／difficulty 的模型响应契约。

**Interfaces:**
- `ApprovalStage { First, Review, Main }`；代替只区分 Small／Main 的阶段，阶段与 provider 选择分离。
- `AuxResponseContract { Text, Approval(ApprovalStage) }` 加入 `AuxCallOptions`；消费任务 2 已迁移的 `OneShotCompletion`，不再改一次返回形状。Text 不带命名函数。
- `ApprovalRequestBudget { used: u8 }`，`new() -> Self`、`try_start(&mut self) -> bool`，最大 2，不 Clone。`classify_approval_for_session` 增加 `budget: &mut ApprovalRequestBudget`；public 独立调用 wrappers 自建 budget。session 私有 `CallApprovalState { budget: ApprovalRequestBudget }` 在一次调度调用进入 admission 前创建，由该调用唯一拥有；preflight 借用、PreparedCall 移入，执行前重检再移回同一调用，不在 preflight／重入／route change 新建。以上生产消费者及生命周期在本任务全部切换，任务 8 只消费现成所有权。
- `ApprovalDecision { verdict: ApprovalChoice, reason: String, audit: ApprovalAudit }`，`ApprovalChoice { Allow, Block }`，`ApprovalAudit { NotRequested, Thinking(String) }` 是解析后内部结果，不作 wire DTO。私有 wire 类型 `FirstApprovalResponse { verdict: ApprovalChoice, reason: String }`、`AuditedApprovalResponse { verdict: ApprovalChoice, reason: String, thinking: String }` 均严格 Deserialize／deny_unknown_fields、重复键报错，字段必填、无 default／可选 thinking／untagged 宽松回退。`parse_approval_response(response: &ConversationResponse, stage: ApprovalStage) -> Result<ApprovalDecision, ApprovalResponseError>` 按已绑定 stage 只选一个 DTO；First 成功为 NotRequested，Review／Main 校验 thinking 清理后非空再为 Thinking。不得用含 thinking 的 DTO 先解析 First 再忽略字段。
- `approval_response_tool(stage: ApprovalStage) -> ToolSpec` 构造唯一 respond_approval：First 的 properties／required 恰好为 verdict／reason，不声明 thinking；Review／Main 恰好为三字段，thinking 为 string 且 minLength 1；两种 additionalProperties 均 false。同一阶段定义用于三协议，每次只声明一份；response 内 exactly one tool，普通正文必须空白，不从 text 提取。
- 消费任务 2 的 AuxLlmFailure，穷尽匹配其 `.error`，不得遗失 endpoint／context_headroom。`may_fallback_to_main(stage: ApprovalStage, failure: &AuxLlmFailure, distinct_from_main: bool) -> bool` 仅在 First＋Insufficient＋(Timeout／ContextExceeded)＋distinct 返回 true；取消／provider 可用性／剩余额度另先检查。输出／内存／鉴权／格式／MaxTokens／普通错误永远 false，不增加探测请求。

- [x] **3.1 添加精确状态机和调用生命周期断言。** First 合法两字段 Allow 1 次；合法两字段 Block→Allow／Block 同 route 2 次；First 额外 thinking（allow／block × 空串／非空／null／其他类型）均直接人工，1 次请求、无 Review／Main，不能先按 verdict 触发复审。第二次失败后人工，无第三次。表驱动穷举 First Timeout 的 Unknown／Sufficient／Insufficient 和同／异模型，只有不足＋distinct 可 Main；本地／provider ContextExceeded 有不足证据且 distinct 可 Main；禁止回退错误即使附 Insufficient 仍人工。实际网络测试证明纯 Timeout 不回退，本地不足 0 首阶段 HTTP；取消各阶段零额外请求／提示，session 重检沿用 CallApprovalState，不超 2 次。
- [x] **3.2 固定阶段 schema 与参数断言。** 三协议分别捕获 First／Review／Main：First properties／required 恰好 verdict／reason，Review／Main 恰好三字段且 thinking minLength 1，各自 additionalProperties false，每请求唯一 respond_approval；不得同发两种 schema 或把 thinking 声明可选。First 256 token、distinct 10 秒否则 30 秒；Review／Main 4096 token、30 秒，API reasoning Off，无新增配置。脱敏转录与待审动作完全相同，仅阶段系统 suffix／响应 schema 不同，不将 First reason 或无效 thinking 正文送入后续请求。虚拟时钟／短测试超时，不实际等 30 秒。
- [x] **3.3 实现分阶段 strict response 与输出迁移。** First `{"verdict":"allow","reason":""}` 可接受，合法 Block 必须仅两字段；额外 thinking 无论值类型均拒绝。Review／Main 缺 thinking、空串、仅空白或清理后为空拒绝，合法非空才审计；Block 清理后空 reason 拒绝，Allow 非空 reason 拒绝。各阶段缺字段／额外／重复键／错误 enum 或类型／multiple 或 unknown tool／free text／MaxTokens 均不可用。First 参数先严格验证再分派 verdict，不吞掉额外字段，不将无效字段正文审计或展示。删除旧 text parser／旧三字段 First assertions，三后端网络 fixtures 改真实对应阶段函数 SSE，不靠 mock 绕过 wire 证明。
- [x] **3.4 实现单向状态机并同步真实 session 调用方。** First Block→同 route Review；失败只有 may_fallback_to_main 为 true 才 Main，第二次任何结果都终止。try_start 在每次模型尝试准备前消费，前置本地失败也不重置额度。迁移 tool_calls 的 classify 参数、ClassifierStage::Small 引用、CallApprovalState 创建／移动／重检归还，绝不临时在调用点创建独立 budget。保留 disabled／ACP scope 检查、取消和零传输重试；此任务结束即可编译 session，不依赖任务 8 补 API。
- [x] **3.5 落实日志隔离。** `tandrio::approval_audit` debug 仅成功 Review／Main 输出阶段、实际 endpoint、安全 verdict／reason 和脱敏 thinking；audit 截断 8000 字符、audit_truncated。先检查该日志级别启用再分配审计字符串。所有 Debug／error 实现不输出 raw response 或 thinking。返回给 session 的 ApprovalVerdict 不携带 thinking。
- [x] **3.6 端点 warning。** `tandrio::approval` warning 记录阶段、fixed failure code 与实际 endpoint；schema 失败取 OneShotCompletion.endpoint，全部 wire／请求失败取 AuxLlmFailure.endpoint，None 明确 endpoint_unknown，绝不从旧路由重建。区分 explicit_unsupported／structured_contract_violation／incomplete_termination／request_failed；UI 只有短安全身份／说明，无 server body／URL／thinking。
- [x] **3.7 日志测试不是 wiring 测试。** 用线程／future scoped subscriber 捕获真实日志：同端点连续两次 warning，同 origin 不同路径 endpoint_id 不同；guarded 普通 500／Transport／Timeout 与 structured 失败均指向实际 B 而非旧 A。endpoint None 的本地失败显式 unknown。fixture secret／userinfo／path／query／header／raw thinking 不进用户事件／历史，audit 仅脱敏截断版本；不设置全局 subscriber。
- [x] **3.8 一次验证。** `cargo test --offline -p shell --test aux_model --test auto_approval_e2e --features test-support --message-format short`；`cargo test --offline -p shell --lib session::tool_calls::tests --features test-support --message-format short`。必须包含三后端、回退必要条件、跨重检额度、阶段迁移及诊断；消费者在同一任务内完成，不靠跳过 session 编译通过。

### 任务 1–3 实测记录

- 三协议强制命名工具及请求预算已验证。一次性采样先核对原始 SSE 终止证据，再交给共享归一化流程。采样结果保留实际端点安全标识和类型化失败。端点尚未解析的失败标记为 `endpoint_unknown`。
- First 使用两字段裁决，Review 与 Main 使用三字段裁决。Review 在发送前核对 First 实际端点。每个调用最多两次模型尝试，单独超时和普通请求失败均不触发 Main。Shell 定向回归验证了真实 preflight 共享同一调用额度；生产路径上的新增 Shell 证据重检仍属任务 8。
- 任务 1 通过 102 项编码和预算测试。任务 3 修复后通过 607 项 Shell 单元和集成测试。最终修复波次通过 216 项受影响测试。
- 下列最终联合命令退出 0，11 个测试目标共 307 项通过，含 ACP 5 项和 CLI 4 项。全部使用本地 mock。改动文件的格式与差异空白检查均通过。
- 中间一次 Responses 完成事件归属用例失稳，原因未确认。独立复跑及后续联合测试均通过。共享增量缓存一次缺失，复用原 target 单作业重试通过。

```sh
cargo test -j 1 --offline -p protocol -p sampler -p shell -p acp -p tandrio \
  --features shell/test-support,acp/test-support,tandrio/test-support \
  --test chat_completions --test responses --test messages --test one_shot \
  --test chat_completions_sse --test responses_sse --test messages_sse \
  --test aux_model --test auto_approval_e2e --test auto_and_small_model \
  --test small_model_and_auto_cli --message-format short --no-fail-fast --quiet
```

## Task 4: 有界 Shell 文件语义分析

**Files:**
- Create: `crates/tools/src/shell_ast/access.rs`、`access_commands.rs`。
- Modify: `crates/tools/src/shell_ast/{mod,safety_rules}.rs`、`crates/tools/src/lib.rs`；环境证据类型与原因随本任务导出，实际环境采集／派发绑定在任务 8。
- Test Create: `crates/tools/tests/shell_access.rs`；已有 `shell_ast.rs` 保持只读并发行为。

**Interfaces:**
- `ShellEnvironmentEvidence { policy: ReadonlyEnvPolicy, issue: Option<ShellAnalysisIssue>, fingerprint: [u8; 32] }`；来源必须是执行器实际环境的检查，不是单凭 exports 为空。环境值不进 Debug，fingerprint 仅用于绑定，不打印。issue 包含 StartupEnvironmentUnverified；Untrusted、未清除的危险启动影响或无法兑现绑定均不完整。
- `ShellAnalysisContext<'a> { cwd: &'a Path, exports: &'a [(String, String)], shell: &'a BackendShell, environment: &'a ShellEnvironmentEvidence }`；分析器不读宿主环境／磁盘，环境证据由任务 8 从实际后端和启动参数采集后传入。
- `ShellAccessKind { Read, Edit }`；`ShellPathExtent { Entry, Tree }`；`ShellFileAccess { kind: ShellAccessKind, path: PathBuf, extent: ShellPathExtent, source: Range<usize>, identity_invalidated: bool }`。
- `ShellTransferKind { Copy, Move, Install }`、`ShellDestinationMode { Infer, Directory, Exact }`；`ShellDeferredWrite { kind: ShellTransferKind, source_accesses: Vec<usize>, destination: PathBuf, mode: ShellDestinationMode, source: Range<usize>, identity_invalidated: bool }`。索引指向本 analysis.files 中每个源的 Read 访问，借用其路径／递归范围，不复制源路径；Move 另保留源位置 Edit。mode 固化常规／-t／-T 等已支持选项语义；不能用 span 替代关联。
- `ShellAnalysis { files: Vec<ShellFileAccess>, deferred_writes: Vec<ShellDeferredWrite>, command_spans: Vec<Range<usize>>, issues: Vec<ShellAnalysisIssue>, dangerous: Vec<DangerousShellOperation>, requires_classifier: bool, safety: ShellCommandSafety }`。issues 非空是不完整，files 保留已知源及原始目标的访问候选，遇 issue 仍求值已知 Deny；延迟写入未具体化前不能算完整。声明 `DangerousShellKind { GitDiscard, GitRewrite, GitForcePush, GitRemoteDelete, InfrastructureDestroy }`、`DangerousShellOperation { kind: DangerousShellKind, source: Range<usize> }` 及固定安全 `DangerousShellKind::message(&self) -> &'static str`，任务 6 检测，任务 7 消费，不让宿主展示依赖尚未实现的检测器。
- `analyze_shell_command(command: &str, context: &ShellAnalysisContext<'_>) -> ShellAnalysis`；共享一次 parse／词法 helper，只存必要路径和 span。不执行命令／变量替换／provider；environment.issue 传播到 issues，常规 build 不清除它。
- `ShellAnalysisIssue` 固定枚举含 DynamicPath／UnknownCommand／UnsupportedOptions／UnknownCwd／IdentityMutation／UnsupportedDialect／AnalysisLimit／StartupEnvironmentUnverified／TargetProofUnavailable，提供安全 code()／message()，不回显环境值。

- [ ] **4.1 表驱动测试文件与延迟语义。** spec §5.2 每行正／反例覆盖原列定命令。cp/mv/install 断言实际源索引、Move 源 Edit、Infer／Directory／Exact 目标模式、递归 extent 和 `-t/-T`，不在纯 AST 阶段猜目录类型；路径空格／转义／前导 -／非 ASCII 不丢失。其余 FD／grep pattern／sed／awk 等角色按 spec 验证。
- [ ] **4.2 cwd／组合测试。** `cd dir && cat file` 给新目录，`cd missing; cat file` 保留旧目录可能性或 UnknownCwd；pushd/popd、git -C、条件、循环／函数、子 Shell／管道的范围不能线性假定。静态 sh/bash -c、command/env/nice/nohup/timeout wrapper 递归展开；unsupported option 明确 issue；注释和 quoted here-doc 不执行，unquoted here-doc 内替换要分析。动态 glob／brace／未知变量标记 issue，已知受控常量可展开。
- [ ] **4.3 identity mutation 测试。** `ln -sf .env alias; cat alias`、先 mv 父目录后访问、删除重建、条件／并发路径变化不能复用初始路径证明。能纯静态传播则更新候选，否则 identity_invalidated＋issue；仍保留后续字面量敏感路径以求值 Deny。
- [ ] **4.4 分析限额与性能。** 8 层可分析、9 层 issue；256 候选边界／257 issue，不能 drop tail 后 complete。限制 AST 工作队列和变量／分支候选，避免嵌套输入指数展开。只读 safety 结果和文件权限证据独立；提供内部复用一次 parse 的入口给锁分类，不大规模重写 unrelated AST 代码。
- [ ] **4.5 方言、启动环境与不透明语义。** 未支持方言、eval／解释器内联、未知命令／dynamic wrapper 返回 issues。Verified 环境的纯 echo／printf／test 不因零访问误报；同命令传 StartupEnvironmentUnverified 必须保留 issue，哪怕同时有 routine build 标志。后端 Untrusted、host／snapshot 启动影响的真实采集与零派发验证归任务 8；不把 Shared／Exclusive 锁分类当完整性判断。
- [ ] **4.6 一次验证。** `cargo test --offline -p tools --test shell_access --test shell_ast --message-format short`。在一个最多数十 KB 的混合／嵌套输入上运行微基准或计时，记录限额能在秒内返回；不跑全项目／全 benchmark。

## Task 5: 本地 Shell 文件权限、延迟目标与远程回退

**Files:**
- Create: `crates/tools/src/shell_policy.rs`、`crates/tools/tests/shell_policy.rs`。
- Modify: `crates/tools/src/{rules,lib}.rs`，按需在 `backends/native_fs.rs`、`tool.rs` 的本地实现内封装现有路径解析、缺失检查和文件类型能力。共享 `FileBackend` 与远程协议保持原接口。
- Test reuse: `crates/tools/tests/{resolved_path_guard,remote_policy,workspace_backend}.rs`。

**Interfaces:**
- 本地内部数据 `LocalShellPathEvidence { policy_paths: Vec<PathBuf>, kind: Option<DirectoryEntryKind> }`。kind None 表示已验证不存在。复用 `NativeFileBackend`／`LocalToolFiles` 现有的 `resolve`、`resolve_for_create` 等路径能力与本地类型、缺失检查，采集时遵循实际工作区、权限及根目录约束。policy_paths 覆盖请求路径、实际目标和缺失叶节点的真实父路径，包含符号链接间接性。证据缺失或不完整时保留已知候选并标记 unverifiable。
- `ResolvedShellAccess { access: ShellFileAccess, identity: Option<PathIdentity>, local_evidence: Option<LocalShellPathEvidence> }`。已有 identity 用于后端身份与重检，logical_path 和 opaque token 不充当实际路径或类型证明。远程所需信息无法用既有能力证实时产生 unverifiable，命名空间／身份不符或同调用导致证据失效时同样处理。已知请求路径 Deny 仍独立求值。
- `ShellDestinationEvidence { operation: usize, identity: PathIdentity, local_evidence: LocalShellPathEvidence }` 对应已核验本地 deferred_writes 的索引。远程无法证实的目标保留为未具体化的延迟操作，标记分析不完整。
- `ShellMaterialization { additional: Vec<ShellFileAccess>, issues: Vec<ShellAnalysisIssue> }`；`materialize_shell_accesses(analysis: &ShellAnalysis, destinations: &[ShellDestinationEvidence]) -> ShellMaterialization` 纯函数，消费 Task 4 源关系与已验证目标类型，生成真正写入路径及 extent。不重新 parse；未知／失效／不支持的合并语义返回 issue，不把目录根当唯一写入。Infer 的不存在／文件目标使用精确路径，目录目标按各源 basename 展开；Directory 必须有目录证明，Exact 不自动追加 basename；非法组合不能视为安全空访问。原始目标访问候选保留供已知规则先行求值，不能因缺 metadata 漏掉 `cp public.txt .env` 的已知 Deny。
- `ShellPolicyEvaluation { evaluation: PolicyEvaluation, unverifiable: Vec<ShellAnalysisIssue>, outside_write_boundary: bool }`；`PermissionPolicy::evaluate_shell_accesses(&self, command: &str, analysis: &ShellAnalysis, resolved: &[ResolvedShellAccess], cwd: &Path) -> ShellPolicyEvaluation` 合并原 Bash 与原始／具体化的全部访问，核对 requested 和本地证据中的 policy_paths。Deny 优先，file Allow 不放宽 Bash Ask／Deny，缺必要证据时保留分析不完整结果。
- `PermissionPolicy::evaluate_shell_tree(&self, root: &Path, kind: ShellAccessKind, cwd: &Path) -> ShellPolicyEvaluation`；保守范围关系判断，不枚举目录；确定 Deny 重叠则 Deny，无法证明无交集则 unverifiable。
- 后端编排在任务 8。先在实际本地后端解析路径和取得目标类型，借用任务 4 记录具体化，再核验新生成的实际目标并统一求值。总候选和本地核验路径受限，过期证据失效。纯策略层不读文件系统，直接文件工具接口语义保持现状。

- [ ] **5.1 权限结果测试。** 默认敏感 .env Read／Edit Deny 对 cat／redirect／sed／tee 生效；Bash Allow＋虚拟 Deny 仍 Deny，Bash Ask＋file Allow 仍 Ask。Edit Ask 生成与实际调用／精确目标匹配的 AskMatch，不能用另一个目标或整个调用的旧 approve 绕过。原直接 file 工具规则不变。
- [ ] **5.2 本地目标具体化与身份测试。** 检查请求路径和核验后的实际路径，覆盖 symlink、dangling leaf、父目录 ..；cp public.txt target 的目标不存在／文件／目录分别得到 target／target／target/public.txt，后者命中 Edit Deny 必须拒绝。多源、mv 源 Edit、install -t/-T、递归范围正确；同调用先变目标类型时旧 metadata 不可用，返回 issue，不猜。ln symbolic 不伪造读目标，后续 identity mutation 仍失效。
- [ ] **5.3 范围测试。** 递归 cat/grep／cp／rm root 覆盖被禁子路径不能只查根。选择 literal prefix／确定后缀与现有 CompiledRule 信息做保守交集，未知模式返回 unverifiable。条件 create／目录合并目标不确定不猜。文件树 probe 使用小临时目录，不 scan 巨树或任意 cwd。
- [ ] **5.4 远程分析不完整测试。** fake backend 只有 alias 的逻辑身份和 opaque token 时，凡需核验实际目标、父路径或目标类型的操作均产生 unverifiable。覆盖远程缺 cwd、普通读写需证明和 `cp`／`mv`／`install` 延迟目标缺类型；保留已知请求路径 Deny。断言远程逻辑路径不查本地文件系统，也无新增证明调用。
- [ ] **5.5 一次验证。** `cargo test --offline -p tools --test shell_policy --test resolved_path_guard --test remote_policy --test workspace_backend --message-format short`；`cargo test --offline -p tools --lib rules::tests --message-format short`。

## Task 6: 实际命令上的危险操作与构建测试识别

**Files:**
- Create: `crates/tools/src/shell_ast/dangerous.rs`、`crates/tools/tests/dangerous_shell.rs`。
- Modify: `crates/tools/src/shell_ast/{mod,access,access_commands}.rs`、`crates/tools/src/lib.rs`。

**Interfaces:**
- 消费任务 4 已声明的 DangerousShellOperation／DangerousShellKind 及固定 message()，在 dangerous.rs 实现实际 argv 检测，不重复声明类型或让任务 7 的原因展示依赖本任务。
- 内部 `classify_command(argv: &[Cow<'_, str>]) -> CommandReview`，`CommandReview { danger: Option<DangerousShellKind>, routine_build: bool, unsupported_semantics: bool }`；消费任务 4 的解引号实际 argv，Git 全局选项和 wrappers 只解一次，不另 parse 原始 command。
- routine_build 设定 `ShellAnalysis.requires_classifier = true`，不清除其他 issues／danger／file accesses。任务 8 在任何自动授权之前处理此标志。

- [ ] **6.1 危险矩阵。** 覆盖 spec §6 的 reset hard、force clean、checkout path、`checkout -f/--force`、`switch -f/--force/--discard-changes`、restore、stash drop/clear、`commit --amend` 与 IaC destroy。逐项覆盖 `push --force/-f`、`--force-with-lease`（含带值形式）、`--force-if-includes`、任一 refspec 带 `+` 前缀、`--mirror`、`--delete/-d` 及空源 refspec 删除远端分支和标签。每类在 wrapper／引号拼接／可识别执行路径下仍命中。强制 checkout／switch 必须命中 GitDiscard，AUTO 单次确认且零模型请求。
- [ ] **6.2 反例。** echo／grep／comment／quoted here-doc 危险文本不命中；普通无丢弃选项的 checkout／switch、checkout -b、restore --help、clean -n、push --dry-run、terraform plan -destroy 不误报。checkout -f 搭配创建选项不能仅因 -b 判安全；实际矛盾／不支持组合返回 issue，未知 alias／function／encoded command 不透明而非 safe。为 `rebase`、`filter-branch`、`filter-repo` 的历史改写形态断言没有危险证据，保留既有静态规则、分类器和分析不完整约束。
- [ ] **6.3 构建测试矩阵。** 对每个 cargo check/build/test/fmt/clippy、go build/test/vet、npm/pnpm/yarn test、pytest 断言 routine 标志 true；npm exec／npx／dlx、cargo 自定义子命令、任意 npm run、python -c／未知 runner 不获得例外。参数中的 `$(cat .env)` 或 `> .env` 文件证据仍存在，嵌入 dangerous 子命令仍是危险。
- [ ] **6.4 一次验证。** `cargo test --offline -p tools --test dangerous_shell --test shell_access --test shell_ast --message-format short`。检查 pure-text 反例没有 HumanOnly danger，unknown 分支显式 issue。

## Task 7: 可信宿主单次确认从核心到 TUI／ACP

**Files:**
- Modify: `crates/tools/src/{permission,lib}.rs`。
- Modify: `crates/shell/src/subagents/permission.rs`。
- Modify: `crates/tandrio/src/{permission_ui,permission_headless}.rs`、`session_ui/{commands,session_ops}.rs`、`tui/{card,overlays/permission,app/session_view}.rs`。
- Modify: `crates/acp/src/permission.rs`。
- Test: 上述 permission 单元测试、`crates/tandrio/src/tui/app/tests/permission.rs`、`crates/acp/tests/permission.rs`。

**Interfaces:**
- `OnceApprovalBinding { request_id: String, owner: ExecutionOwner, call_id: String, execution_fingerprint: [u8; 32] }`；nonce 不复用，fingerprint 绑定最终 args／Shell 状态／有效环境指纹／后端／权限与完整 Ask 匹配集合，原值不打印。集合在应用现有授权前取得，普通 Ask 授权完成不误判为集合变化；规则／目标／完整集合改变才使旧回执失效。
- `OnceApprovalReason { Dangerous(DangerousShellKind), Unverifiable(ShellAnalysisIssue) }`。
- `OnceApprovalRequest { tool_name: String, binding: OnceApprovalBinding, preview: PermissionPreview, reason: OnceApprovalReason }`。
- `OnceApprovalReply { Confirmed(OnceApprovalReceipt), Denied, Cancelled, Unavailable }`；receipt 非 Clone／Serialize，host constructor `OnceApprovalReceipt::for_binding(&OnceApprovalBinding) -> Self`，`consume(self, expected: &OnceApprovalBinding) -> bool` 全字段校验且消费一次。仅满足 HumanOnly，不生成 ApprovedAccessSet／PermissionGrant，不隐式满足普通 Ask；它证明受信宿主响应，不证明物理人类。
- `PermissionHandle::request_once(&self, request: &OnceApprovalRequest) -> OnceApprovalReply` async，默认 Unavailable；绝不 default delegate 到普通 request／request_preview。普通 enum PermissionDecision 不改成混合一次 receipt。
- `PermissionAsk` 加受控 action requirement 与类型化 reply carrier：`PermissionAskReply { Standard(oneshot::Sender<PermissionDecision>), Once { binding: OnceApprovalBinding, reply: oneshot::Sender<OnceApprovalReply> } }`。用方法 `is_once()`／`respond_once(approved: bool)`／`respond_standard(decision)` 收口，所有直接 `.reply.send` caller 清迁移。
- `PermissionPreview` 加默认 `requirement: PermissionRequirement { Standard, Once }`（enum Default Standard），不把 nonce／fingerprint 放到普通 UI／ACP 序列化里。所有 struct literal 精确迁移，不能只改一部分 fixture。

- [ ] **7.1 默认与 child 测试。** AtomicPermission::allow_all／HeadlessPermission／未实现 request_once 的自定义句柄返回 Unavailable；普通 grant 不创建 receipt。Child 等待 publication 后透传原 binding，增加展示来源但不替换 execution owner；waiter 计数和取消沿用现有 guards，不能产生或缓存一次 grant。
- [ ] **7.2 TUI 实际动作。** Interactive 与 SessionScoped 实现 request_once，走现有队列。Once 卡只有 Allow once／Reject 两项；a/A、w/W、数字／Enter／鼠标／文本路径都不能产生 AllowSession 或设置 bypass。Standard 卡原行为保持。统一 choices accessor 被绘制、选择移动、hotkey、mouse 共用，不能只隐藏文案却保留快捷行为。
- [ ] **7.3 一次性绑定与授权隔离。** session／turn／call／nonce／fingerprint 任一不同拒绝；环境／Ask 集合改变使旧回执失效。确认不创建普通 ApprovedAccessSet，不满足未授权的精确 Ask。普通 Ask 与 HumanOnly 使用分开流程／卡片，Once 卡无永久选项，普通卡仅对相应规则授权、不能豁免 HumanOnly。迟到 reply／父子同 call_id／队列换卡不串用；UI／ACP 不含 fingerprint／thinking。
- [ ] **7.4 ACP v1／v2。** request_once 复用现有 live-turn／connection／cancel 校验，options 只 allow-once／reject-once；allow-always／reject-always／unknown option 不产生 receipt。受信连接有效 allow-once 返回匹配 receipt；过期、断连、取消保持拒绝／取消。普通 scope memory／grant 逻辑不能被调用，Standard 授权不变。
- [ ] **7.5 一次验证。** `cargo test --offline -p tools --lib permission:: --message-format short`；`cargo test --offline -p shell --lib subagents::permission::tests --features test-support --message-format short`；`cargo test --offline -p acp --test permission --features test-support --message-format short`；`cargo test --offline -p tandrio --lib permission --features test-support --message-format short`。必须包含实际键盘／mouse／line action 的行为断言。

## Task 8: Shell 证据、人工门槛与分类器的 session 集成

**Files:**
- Create: `crates/shell/src/session/shell_approval.rs`。
- Modify: `crates/shell/src/session/{mod,tool_calls}.rs`；`crates/tools/src/{tool,lib}.rs`、`backends/command.rs`、`implementations/bash.rs`（状态／环境的原生及外部派发绑定）、`shell_state.rs`（仅在 snapshot 不足时扩展）。CommandSpec 新字段的直接构造／消费后端按 LSP 引用一并迁移。
- Test: `crates/shell/tests/{policy,auto_approval_e2e,auto_mode_transition}.rs`；tool_calls 内现有 post-lock／remote 单元测试；`crates/tools/tests/bash.rs`。

**Interfaces:**
- 消费任务 3 已在真实 session 建立的 `CallApprovalState`；本任务不重新定义 budget、不在重检创建新实例，继续由同一集成 owner 顺序修改 tool_calls。
- session 私有 `ShellApprovalEvidence { state: Arc<ShellStateSnapshot>, environment: Arc<ShellEnvironmentEvidence>, analysis: ShellAnalysis, resolved: Vec<ResolvedShellAccess>, policy: ShellPolicyEvaluation, command_authority: BackendAuthorityId, workspace_namespace: String, lock_epoch: u64 }`；Debug 脱敏，状态与环境证据单份共享，不复制 exports，不打印指纹。
- `prepare_shell_approval(ctx: &TurnCtx, tool_ctx: &ToolContext, args: &Value, cancel: &CancellationToken) -> Result<ShellApprovalEvidence, ShellApprovalFailure>`，失败为 Cancelled／Denied(String)／BackendFailure(String)，无法校验的路径或延迟目标写入 evidence.policy.unverifiable。先采集后端 ReadonlyEnvPolicy、实际继承／清理规则及有效 exports，使用现有 has_unsafe_shell_env_override；Unknown／Untrusted／不能兑现派发绑定均生成 StartupEnvironmentUnverified，不能只取 Exclusive 锁。
- `ShellReviewRequirement { None, Classifier, HumanOnly(OnceApprovalReason) }`；`review_requirement(evidence: &ShellApprovalEvidence, auto: bool) -> ShellReviewRequirement` 在 AUTO 将 danger／analysis.issues／policy.unverifiable 归 HumanOnly，否则 routine_build 归 Classifier；非 AUTO None。此 enum 不吞掉 policy.evaluation.ask_matches：普通 Ask 的精确授权另独立求值，Deny／硬边界始终先拒绝。
- `PreparedCall` 沿用任务 3 的 CallApprovalState，另携带 evidence、receipt 和 binding；一次回执／额度均不能 Clone。ApprovalOrigin::TrustedOnce 要求 post-lock recheck，但不是“普通 Ask 已授权”的证明；现有 Ask 授权状态保持独立。
- `ToolContext` 加 `approved_shell_state: Option<Arc<ShellStateSnapshot>>`、`approved_shell_environment: Option<Arc<ShellEnvironmentEvidence>>`；`CommandSpec` 同步携带 `approved_shell_environment: Option<Arc<ShellEnvironmentEvidence>>` 给外部派发后端，不能在 ToolContext 转换时丢失证明。Bash／执行后端在状态锁与实际派发点比对受批状态／环境，并使用同份有效启动配置；原生、外部、前后台路径均覆盖，不能先校验再读取另一份可变配置。无法兑现环境检查／绑定的后端始终 Unverifiable，不凭空变 Verified。新增 `ToolControl::ShellStateChanged` 在尚未派发时回 session，状态或环境不符均走同调用重检，不提交普通主模型输出；所有穷尽 caller 更新。

- [ ] **8.1 preflight 顺序与双条件。** 真 builtin Bash（含 deferred 解包）在 automatic_origin 前绑定有效状态／启动环境／后端；已知 Deny／硬边界先拒绝。AUTO HumanOnly 先于所有自动授权，routine Classifier 也不能被宽泛 Allow／记忆／grant 跳过。HumanOnly 与未满足普通 Ask 分开处理，均满足才可执行；receipt 不能替代 ask_matches 授权，普通 grant 也不能替代 receipt。任一等待后重核两个条件，非 AUTO 保持旧 Ask／bypass 语义；automatic_only 需异步证据时回正常流程。
- [ ] **8.2 本地目标具体化和远程确认。** 按实际执行后端区分本地与远程。本地复用同一 authority 的路径解析与目标类型检查，依据 deferred_writes 具体化并核验实际读写目标，再合并访问和硬边界。同调用变更身份或类型使旧证据失效，总候选超限返回 issue。远程凡需路径或目标类型证明且现有能力无法证明，产生 incomplete。用 fake 后端覆盖普通远程路径与延迟目标在宽泛 Allow 下仍须 request_once、零模型、未确认零派发；已知请求路径 Deny 直接拒绝。另验证无需路径证明的远程调用与非 AUTO 维持既有裁决语义。
- [ ] **8.3 启动环境与完整授权用例。** host BASH_ENV、snapshot ENV、后端 Untrusted，各配 echo ok＋宽泛 Allow，未证明实际已清除启动影响时，零模型、必 request_once、未确认零派发。已清理且实际执行使用同环境才允许完整证明，等待中变更环境使旧回执失效；使用 scoped 依赖／fake backend 或隔离子进程注入环境，不在并发测试中修改全局进程环境。另覆盖 .env 已知 Deny 零执行／零模型／零提升提示、unknown AUTO 只一次确认、非 AUTO 除新增已知规则外行为不变、危险任务原文明确要求仍确认。
- [ ] **8.4 常规命令与普通 Ask 交集。** 所有列定 cargo/go/npm/pnpm/yarn/pytest 仍分类；附加 .env 访问／动态替换／startup issue 分别优先 Deny／HumanOnly。`git reset --hard; cat approval-required.txt` 测试两个独立要求：只确认 HumanOnly、只授权 Ask 均零执行，两者满足才执行；再覆盖等待中新增 Ask／目标改变、预有普通 grant 不免 HumanOnly。Once 不写普通 grant，普通 Ask 按其现有精确 scope 授权，不能授予危险门槛永久豁免。
- [ ] **8.5 执行前与锁一致性。** 合适 mutation lock 下重核 policy／ask_matches／本地目标证据／snapshot／启动环境；有效共享只读证明不无故降级独占。失效后 release／reacquire，不持锁等待模型／用户。变化重走 preflight、旧 receipt 失效，沿用 CallApprovalState；HumanOnly 仍 request_once，只有 Classifier 额度耗尽才普通人工。最终状态／环境比较与脚本生成、派发配置绑定连贯，ShellStateChanged 回同调用，不重用批准／重置额度。
- [ ] **8.6 stale-binding 用例。** gates 模拟 cwd/export／host 启动环境或后端清理策略变化、symlink／目标类型变更、policy 新增 Ask／收紧 Deny、backend 重绑、AUTO 切走再切回、父子同 call_id。每例旧批准不派发新动作，Deny 优先、Ask 不被receipt略过、取消零提示；两次额度已耗尽不得发第 3 次。
- [ ] **8.7 tool output 调用方迁移。** 新 Deny／Unavailable 的真实 InvocationOutcome 和 turn 收尾要贯通批次暂停、同批后续 skip、子代理 waiter；更新旧调用方对拒绝文案／原文本裁决的 assertions，不仅更新直接测试。request_once 不能被旧 grant recording 分支再次写 session 授权。
- [ ] **8.8 一次验证。** `cargo test --offline -p shell --test policy --test auto_approval_e2e --test auto_mode_transition --features test-support --message-format short`；`cargo test --offline -p shell --lib session::tool_calls::tests --features test-support --message-format short`；`cargo test --offline -p tools --test bash --message-format short`。新增 shell cases用 fake command backend 记录是否执行，不实际 git reset／push／IaC destroy。

## Task 9: 跨宿主回归、用户文档和最终验收

**Files:**
- Modify Test: `crates/acp/tests/{auto_and_small_model,permission,client_terminal}.rs`、`crates/shell/tests/multiagent_acceptance.rs`、`crates/tandrio/src/tui/app/tests/permission.rs`、`crates/tandrio/tests/{small_model_and_auto_cli,acp_stdio}.rs`（仅直接受影响的 case）。
- Modify: `docs/configuration.md`，需要同步中文说明时按该文件现有约定；不添加会话日志／实施叙事。

**Interfaces:** 消费任务 1–8 的最终契约，不新增第二套审批／日志配置或测试专用 production 绕过开关。

- [ ] **9.1 ACP guarded 双后端回退。** v1／v2、native／guarded 均验证 Named wire／permit 身份／aux scope、真实单次选项、无法重放的回执、子代理来源。模型不支持工具强制且连续失败时 warning 指向实际端点，无非结构化请求。使用本地 mock，拒绝路径不真实调用危险命令。
- [ ] **9.2 Audit 与 UI 不泄漏。** 构造 Review thinking 包含标记、秘密模式和控制字符，debug audit 只有脱敏／截断版本；TUI 文本、ACP 输出、主／子历史及下一次模型输入不含 thinking 标记。用户只看固定安全原因和短 provider/model；同 origin 多路径诊断能区分。
- [ ] **9.3 实际 TUI 表面。** 用 provider-free disposable fixture／现有测试入口驱动 PTY，查看 once 卡的命令长尾、原因、父子身份、窄窗口、扩展／滚动。确认无 Always／bypass 选项，快捷键／mouse 不能偷过；Esc 取消和迟到回复不执行。fixture 完成后删除，记录实际表面结果；没有可运行表面时用临时脚本并明确视觉限制，不把单元 render 断言称作 PTY 观察。
- [ ] **9.4 更新用户文档。** 准确说明所有模式下的本地 Shell 路径规则、远程路径或延迟目标无法证明时的 AUTO 单次确认、AUTO 危险／启动环境不明／未知的一次确认门槛、HumanOnly 与普通 Ask 分别满足、常规命令仍分类且不隔离进程内部、最多两次／预算／等待、回退三个必要条件与一般失败的实际端点诊断。纠正旧“单独超时就升级”和 free-text 裁决描述；不写不存在的 hints／thinking 配置，不夸大为 OS 沙箱。
- [ ] **9.5 最终聚焦回归。** 串行重跑任务 1–8 在最后一次相关产品 edit 后受影响的目标和其直接调用方；新增验收 filter 至少 1 个实际测试。跨宿主新增 case 的命令：`cargo test --offline -p acp --test auto_and_small_model --test permission --features test-support --message-format short`；`cargo test --offline -p acp --test client_terminal --features test-support --message-format short auto_approval`（为新增 case 使用该前缀）；`cargo test --offline -p shell --test multiagent_acceptance --features test-support --message-format short auto_approval`；`cargo test --offline -p tandrio --test acp_stdio --test small_model_and_auto_cli --features test-support --message-format short auto_approval`。既有直接受影响 case 名不匹配时逐个显式运行，不通过窄 filter 隐藏失败。
- [ ] **9.6 最终静态检查与评审。** `cargo clippy --offline -p protocol -p sampler -p tools -p shell -p acp -p tandrio --all-targets --features shell/test-support,acp/test-support,tandrio/test-support --message-format short -- -D warnings`；`cargo fmt --all -- --check`。没有产品 edits 待处理再运行一次，格式如需修复则只针对变更文件，随后重跑受影响验证。请求最终安全／正确性 review，修复范围内 findings 后按同样规则重新验证。报告确实运行的测试、数量／结果、PTY 观察及任何环境限制，不声称未运行的检查已通过。

## 计划自检与交付条件

- [x] Spec §4 优先级、§5 本地操作／cwd／身份／延迟目标、远程无法证明的回退和分析限额分别落在任务 4、5、8。
- [x] §6 全部危险命令族、强推／远端删除变体、暂不列入的历史改写命令和可信单次确认，分别由任务 6、7、8 覆盖。未知命令的分析不完整门槛和常规构建的分类器要求均先于宽泛 Allow。
- [x] §7 两次预算、回退必要条件与真实上下文证据、三类失败、256／4096 token、First 两字段与 Review／Main 三字段、thinking 审计、取消与重检落在任务 2、3、8。
- [x] §8.6 的小范围验证和停止条件落在任务 0。通过后，§8 三协议 wire、严格终止、成功及全部适用失败的实际端点、安全日志和无降级分别落在任务 1、2、3、9。
- [x] 任务 3 在验证前完成 session 消费者与额度所有权切换，任务 7 依赖 4；本地延迟目标／路径证据、启动环境、普通 Ask 与 receipt 的接口先定义再消费。
- [x] Planned tests 验证行为与副作用而非源码文本／仅 wiring／长度增加；危险操作只模拟不真实执行。具体测试名和关键断言见下节。
- [ ] 执行方式选定后按任务依赖推进；本计划不自动授权提交、真实服务商请求或修改用户无关工作。

## 每个任务的最小具名回归与关键断言

以下是对应 test step 的固定名称和核心断言，fixtures 按现有测试文件的 helper 构造，变量为该具名 case 的实际捕获值；不是新增 production stub。各任务的表驱动矩阵还须覆盖上文列定的全部输入，不仅此处一个 happy path。

### 任务 0：`approval_evidence_slice` 系列

三项具名用例及通过标准见任务 0。观测使用真实编码、SSE、采样结果与诊断日志，只 mock 外部端点和 permit 来源。

### 任务 1：`named_approval_tool_choice_preserves_wire_and_budget`

```rust
assert_eq!(chat["tool_choice"], json!({"type":"function","function":{"name":"respond_approval"}}));
assert_eq!(responses["tool_choice"], json!({"type":"function","name":"respond_approval"}));
assert_eq!(messages["tool_choice"], json!({"type":"tool","name":"respond_approval","disable_parallel_tool_use":true}));
assert_eq!(chat["parallel_tool_calls"], false);
assert!(too_small_builder.set_tool_choice(&ToolChoice::Named("respond_approval".into())).is_err());
```

### 任务 2：`named_one_shot_requires_original_terminal_evidence`

```rust
assert!(matches!(missing_chat_finish, Err(OneShotFailure { error: OneShotSamplingError::StructuredResponse { .. }, .. })));
assert!(matches!(messages_pause_turn, Err(OneShotFailure { error: OneShotSamplingError::StructuredResponse { .. }, .. })));
assert!(matches!(responses_incomplete, Err(OneShotFailure { error: OneShotSamplingError::StructuredResponse { .. }, .. })));
assert!(matches!(tiny_output_config, Err(OneShotFailure { error: OneShotSamplingError::OutputLimit { .. }, .. })));
assert!(matches!(tiny_context_room, Err(OneShotFailure { error: OneShotSamplingError::ContextHeadroom { .. }, context_headroom: ContextHeadroomEvidence::Insufficient, .. })));
assert!(matches!(denied_memory, Err(OneShotFailure { error: OneShotSamplingError::ContentBudget { .. }, .. })));
assert_eq!(preflight_rejection_http_count, 0);
assert_eq!(guarded_http_500.endpoint.as_ref().unwrap().endpoint_id, actual_b.endpoint_id);
assert_eq!(guarded_transport_failure.endpoint.as_ref().unwrap().endpoint_id, actual_b.endpoint_id);
assert_eq!(guarded_timeout.endpoint.as_ref().unwrap().endpoint_id, actual_b.endpoint_id);
assert!(local_endpoint_unknown.endpoint.is_none());
```

### 任务 3：`approval_review_uses_same_route_once_and_isolates_audit`

```rust
assert_eq!(calls.len(), 2);
assert_eq!(calls[0].route, calls[1].route);
assert_eq!(calls[0].options.max_output_tokens, 256);
assert_eq!(calls[1].options.max_output_tokens, 4096);
assert_eq!(calls[1].options.timeout, Duration::from_secs(30));
assert!(!ui_events.contains("AUDIT_ONLY_MARKER"));
assert!(!main_history.contains("AUDIT_ONLY_MARKER"));
assert!(!calls[1].input_text.contains("FIRST_REASON_MARKER"));
assert!(calls[0].request.tools[0].parameters["properties"].get("thinking").is_none());
assert_eq!(calls[0].request.tools[0].parameters["required"], json!(["verdict", "reason"]));
assert_eq!(calls[1].request.tools[0].parameters["required"], json!(["verdict", "reason", "thinking"]));
assert_eq!(calls[1].request.tools[0].parameters["properties"]["thinking"]["minLength"], 1);
```

再命名 `approval_unsupported_endpoint_repeats_safe_diagnostic`，断言每次独立调用失败均有 warning、每次只有一次 HTTP、endpoint_id 对同 host 不同 path 有差异，所有事件不含 fixture 原始秘密与 URL path/query。

增加 `approval_main_fallback_requires_context_evidence`：对任务 3.1 的错误／证据／模型组合表驱动实际分类入口，断言纯 Timeout 的 Unknown／Sufficient 都只有 1 次尝试；满足全部条件才有 Main，禁止回退类别即使有 Insufficient 也无 Main。增加 session 的 `approval_budget_survives_preflight_reentry`，捕获真实 session 两次重检仍使用同一调用额度，已用 2 次后新增模型请求为 0；不以独立 wrapper 调用冒充生命周期测试。

增加 `approval_first_rejects_any_thinking_without_second_request`：三协议真实请求／SSE，表驱动 allow／block × thinking 空串／非空／null／非字符串，断言 First schema 不声明 thinking，实际响应均转人工、模型请求恰好 1、执行次数 0、无效 thinking 标记不进 audit／UI／历史。对应 `approval_audited_stages_require_nonempty_thinking` 覆盖 Review／Main 的缺失、空串、纯空白、清理后为空和合法非空文本，前四者人工、有效文本仅脱敏有界审计；不得把这些无效情况变成第三次请求。

### 任务 4：`shell_access_cwd_and_identity_mutation_never_reuse_old_target`

```rust
assert!(cd_and.files.iter().any(|a| a.path == root.join("dir/file")));
assert!(changed_alias.issues.iter().any(|i| matches!(i, ShellAnalysisIssue::IdentityMutation))
    || changed_alias.files.iter().any(|a| a.path == root.join(".env")));
assert!(over_depth.issues.iter().any(|i| matches!(i, ShellAnalysisIssue::AnalysisLimit)));
assert!(fd_dup_only.files.is_empty());
assert!(startup_unverified.issues.iter().any(|i| matches!(i, ShellAnalysisIssue::StartupEnvironmentUnverified)));
assert_eq!(copy_analysis.deferred_writes[0].source_accesses.iter().map(|i| copy_analysis.files[*i].path.as_path()).collect::<Vec<_>>(), vec![source_file.as_path()]);
assert!(matches!(copy_analysis.deferred_writes[0].mode, ShellDestinationMode::Infer));
```

### 任务 5：`shell_file_deny_outranks_bash_allow_for_each_target`

```rust
assert!(matches!(evaluation.evaluation.verdict, Some(PolicyVerdict::Deny(_))));
assert!(missing_remote_identity.unverifiable.len() > 0);
assert!(matches!(recursive_sensitive_tree.evaluation.verdict, Some(PolicyVerdict::Deny(_)))
    || !recursive_sensitive_tree.unverifiable.is_empty());
assert!(remote_alias_without_proof.unverifiable.len() > 0);
assert!(!remote_deferred_target.unverifiable.is_empty());
assert!(matches!(known_remote_request_deny.evaluation.verdict, Some(PolicyVerdict::Deny(_))));
assert!(copy_to_directory.additional.iter().any(|a| a.path == root.join("target/public.txt")));
assert!(copy_to_missing.additional.iter().any(|a| a.path == root.join("target")));
assert!(!stale_destination_type.issues.is_empty());
```

### 任务 6：`dangerous_shell_uses_argv_not_inert_text`

```rust
assert!(reset_hard.dangerous.iter().any(|d| d.kind == DangerousShellKind::GitDiscard));
assert!(delete_tag.dangerous.iter().any(|d| d.kind == DangerousShellKind::GitRemoteDelete));
assert!(empty_source_branch.dangerous.iter().any(|d| d.kind == DangerousShellKind::GitRemoteDelete));
assert!(empty_source_tag.dangerous.iter().any(|d| d.kind == DangerousShellKind::GitRemoteDelete));
assert!(!force_with_lease.dangerous.is_empty());
assert!(!forced_refspec.dangerous.is_empty());
assert!(!mirror_push.dangerous.is_empty());
assert!(forced_checkout.dangerous.iter().any(|d| d.kind == DangerousShellKind::GitDiscard));
assert!(discarding_switch.dangerous.iter().any(|d| d.kind == DangerousShellKind::GitDiscard));
assert!(ordinary_switch.dangerous.is_empty());
assert!(rebase.dangerous.is_empty());
assert!(filter_branch.dangerous.is_empty());
assert!(filter_repo.dangerous.is_empty());
assert!(echo_text.dangerous.is_empty());
assert!(git_clean_dry_run.dangerous.is_empty());
assert!(pytest.requires_classifier);
assert!(!npx_runner.issues.is_empty());
```

### 任务 7：`once_confirmation_cannot_be_granted_or_replayed`

```rust
assert!(matches!(automatic_handle_reply, OnceApprovalReply::Unavailable));
assert!(!wrong_turn_receipt.consume(&expected_binding));
assert_eq!(once_choice_labels, ["Allow once", "Reject"]);
assert!(!mode_after_w_hotkey.bypass());
assert!(session_grants_after_once.is_empty());
assert!(ordinary_approved_accesses_after_once.is_empty());
```

### 任务 8：`auto_shell_gate_precedes_allow_and_rechecks_bound_state`

```rust
assert_eq!(dangerous_with_bash_allow.model_requests, 0);
assert_eq!(dangerous_with_bash_allow.once_requests, 1);
assert_eq!(dangerous_without_host.executions, 0);
assert_eq!(routine_test_with_bash_allow.model_requests, 1);
assert_eq!(known_env_deny.executions, 0);
assert_eq!(known_env_deny.once_requests, 0);
assert!(stale_shell_case.model_requests <= 2);
assert_eq!(stale_shell_case.unapproved_executions, 0);
assert_eq!(host_bash_env_with_allow.model_requests, 0);
assert_eq!(host_bash_env_with_allow.once_requests, 1);
assert_eq!(host_bash_env_without_confirmation.executions, 0);
assert_eq!(remote_unverifiable_path.model_requests, 0);
assert_eq!(remote_unverifiable_path.once_requests, 1);
assert_eq!(remote_unverifiable_path.executions, 0);
assert_eq!(remote_unverifiable_destination.model_requests, 0);
assert_eq!(remote_unverifiable_destination.once_requests, 1);
assert_eq!(remote_unverifiable_destination.executions, 0);
assert_eq!(human_only_confirmed_but_ask_pending.executions, 0);
assert_eq!(ask_granted_but_human_only_pending.executions, 0);
assert_eq!(both_requirements_satisfied.executions, 1);
assert_eq!(new_ask_after_confirmation.unapproved_executions, 0);
```

### 任务 9：`auto_approval_cross_host_keeps_thinking_out_of_history`

```rust
assert!(!parent_transcript.contains("AUDIT_ONLY_MARKER"));
assert!(!child_transcript.contains("AUDIT_ONLY_MARKER"));
assert!(!acp_payload.contains("AUDIT_ONLY_MARKER"));
assert!(safe_audit_contains_redacted_thinking);
assert_eq!(repeated_unsupported_attempts, repeated_safe_warning_count);
```

所有上述具名测试采用对应任务内的实际 fixture／captured result，不为凑断言构造假计数或 mock 一个绕过 production 裁决的 verdict。
