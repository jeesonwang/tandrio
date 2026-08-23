# nanobuild 与 Grok Build 通用 Agent 对齐报告

- 审查日期：2026-08-21
- nanobuild 基线：`a09f966`（`nanobuild-mvp`）
- Grok Build 参考版本：`9fabade`（`main`）参考实现：`/Users/wjs/work/ossp/grok-build`
- 审查范围：对话协议、上下文计量、权限与安全、会话恢复、项目规则、工具调度和扩展接口
- 审查性质：只读架构审查；本报告不包含实现修改
- 核心前提：nanobuild 是可接入多方 provider 的通用 Agent，不复制 xAI/Grok 私有协议

## 1. 执行摘要

nanobuild 已完成三种请求形状、可配置鉴权/请求头/query 参数、通用模型目录发现、上下文压缩、工具调用截断语义和基础会话恢复等重要能力。下一阶段最值得参考 Grok Build 的，不是其私有请求头、认证、模型目录或完整产品功能，而是已经被实际运行验证过的通用 Agent 行为边界。

建议按以下顺序继续建设：

1. provider 返回的 reasoning 和 opaque state 无损往返；
2. 使用 provider usage 校准上下文计量；
3. 增加 hard-deny 权限规则和 workspace 写边界；
4. 为每个 prompt 建立文件快照，并提供 `/rewind`、随后提供 `/fork`；
5. 按实际访问路径动态加载目录级 `AGENTS.md`；
6. 在权限预检后安全地并行执行工具；
7. 增加 Skills/MCP 扩展接口；
8. ACP、结构化 headless 输出、子代理等根据产品方向后置。

其中前四项直接关系到 provider 正确性、上下文稳定性和用户代码安全，应优先于新增 UI 或高级编排能力。

## 2. 对齐原则与明确排除项

### 2.1 应对齐的内容

- provider 无关的内部对话语义；
- 完整、可恢复的会话状态；
- 权威 usage 与本地估算之间的校准机制；
- 可验证的权限决策顺序和安全边界；
- tool call ID、执行结果和持久化记录的一致性；
- 可插拔能力的生命周期、超时、取消和输出预算；
- 对旧会话格式和缺失 provider 字段的兼容降级。

### 2.2 不应直接对齐的内容

以下内容属于 Grok/xAI 部署细节，不应进入 nanobuild 的通用核心：

- `x-grok-context-window`；
- `x-grok-max-completion-tokens`；
- `x-models-etag`；
- xAI session auth、`/models-v2` 和 cli-chat-proxy 特殊逻辑；
- Grok 专用 telemetry、计费字段和远程配置；
- 默认加载 Grok、Claude 或 Cursor 的全部兼容目录；
- 直接复制 Grok Build 的大型插件市场、工作流和组织管理系统。

当前“忽略 `x-grok-*` 响应头”的测试符合 nanobuild 的通用 provider 定位，应保留。

### 2.3 推荐的模型能力优先级

通用模型能力建议保持以下优先级：

```text
用户显式配置
    > 通用模型目录发现
    > 可选 provider adapter
    > 内置默认值
```

如果未来某个 provider 只能通过私有响应头或专用目录提供能力，应实现独立、默认关闭的 provider adapter，而不是在 sampler 主流程中识别厂商字段。

## 3. 当前已经基本对齐的能力

下列部分不建议重复重构：

- Chat Completions、Responses、Messages 三种 wire shape 与内部会话类型解耦；
- `auth_scheme`、额外 headers、环境变量 headers 和 query 参数独立配置；
- 支持无鉴权本地模型服务和跨域模型目录的凭据隔离；
- 显式 `context_window`、`max_completion_tokens` 优先于自动发现；
- Chat Completions 使用 `max_tokens`，Responses 使用 `max_output_tokens`，Messages 使用 `max_tokens`；
- tool call 优先于 max-token/incomplete 终止，并保留 Responses incomplete usage；
- context overflow 与 output truncation 分开处理；
- 固定 `32_768` summary reserve、整数阈值比较和压缩输入降级；
- 取消、后台 bash、UTF-8 流式输出和 bounded preview channel 已具备回归覆盖；
- 通用 provider 错误 envelope、`Retry-After` HTTP-date 和 `x-should-retry` veto 已覆盖。

## 4. 对齐项总览

| 编号 | 优先级 | 对齐项 | 主要收益 |
| --- | --- | --- | --- |
| NB-PARITY-001 | 高 | provider reasoning/opaque state 无损往返 | 保证多轮工具调用、续会话和 provider cache 的正确性 |
| NB-PARITY-002 | 高 | 权威 usage 与本地 token 估算闭环 | 避免长会话压缩过早或过晚 |
| NB-PARITY-003 | 高 | hard-deny 权限规则与 workspace 写边界 | 防止 bypass、绝对路径和 shell 绕过安全策略 |
| NB-PARITY-004 | 高 | prompt 文件快照、rewind 与 fork 基础 | 提供可靠撤销并避免覆盖用户后续修改 |
| NB-PARITY-005 | 中 | 按访问路径动态加载 `AGENTS.md` | 遵守 monorepo 子目录和外部目录的局部规则 |
| NB-PARITY-006 | 中 | 权限预检后的安全并行工具执行 | 降低多个只读/独立工具调用的等待时间 |
| NB-PARITY-007 | 中 | Skills/MCP 扩展接口 | 在不膨胀内置工具集的情况下增加能力 |
| NB-PARITY-008 | 条件性 | 结构化 headless 输出与 ACP | 支持 CI、IDE、SDK 和评测系统接入 |

## 5. 详细对齐建议

### NB-PARITY-001：provider reasoning/opaque state 无损往返

优先级：高

当前证据：

- `crates/nanobuild-types/src/conversation.rs` 的 `ConversationItem` 只有 `System`、`User`、`Assistant`、`ToolResult` 和 `SystemReminder`；
- `crates/nanobuild-sampler/src/stream/messages.rs` 收到 thinking delta 后只发送 UI 事件；
- `crates/nanobuild-sampler/src/stream/responses.rs` 收到 reasoning delta 后只发送 UI 事件；
- `crates/nanobuild-shell/src/session/turn.rs` 最终只持久化 assistant text 和 tool calls。

问题：

- Anthropic thinking signature、Responses encrypted reasoning 等 provider state 无法进入下一轮请求；
- Responses 中服务端已执行的 web search/code interpreter 等 item 无法保存；
- 会话恢复、压缩和 fork 后无法重建 provider 看到的原始上下文；
- 某些 provider 的 prompt cache 或前缀 cache 可能因为重放形状变化而失效。

建议边界：

1. 在内部类型中增加 provider-neutral 的 reasoning item；
2. 可展示文本与不可解释的 opaque provider state 分开保存；
3. opaque state 必须标记其 backend/provider kind，只允许对应 encoder 回放；
4. 增加 server-side/backend tool item，避免误交给本地 `ToolBridge` 执行；
5. 为用户消息预留 `ContentPart`，但图片输入 UI 可后置；
6. compaction、token estimation、JSONL 和三种 encoder 必须同时支持新 item。

可参考的 Grok Build 边界：

- `xai-grok-sampling-types/src/conversation.rs`：`Reasoning`、`BackendToolCall`、`ContentPart`；
- `xai-grok-sampler/src/stream/messages.rs`：thinking/signature 聚合；
- `xai-grok-sampling-types/src/conversation/responses.rs`：reasoning item 往返。

验收标准：

- Messages thinking text + signature 经“响应 -> JSONL -> load -> 下一轮请求”保持一致；
- Responses encrypted reasoning 和 item 顺序可以 byte-stable 往返；
- Chat Completions 不支持 opaque state 时安全忽略，而不是错误串到 assistant text；
- 缺少 reasoning 的普通 provider 行为不变；
- compaction 不制造孤立 reasoning/backend tool item。

### NB-PARITY-002：权威 usage 与本地 token 估算闭环

优先级：高

当前证据：

- `crates/nanobuild-shell/src/session/turn.rs` 在每次采样前重新使用 `estimate_request_token_budget`；
- `ConversationResponse.usage` 会从 sampler 返回，但 shell/chat state 不记录它；
- `TokenUsage` 目前只有 `input_tokens` 和 `output_tokens`；
- 自动压缩主要由 bytes/4 估算触发。

问题：

- 本地估算无法观察 provider chat template、隐藏 reasoning、缓存和协议包装开销；
- 长会话中估算偏差会累计，导致压缩过早或过晚；
- 新增 reasoning/图片后偏差会进一步扩大；
- 无法为 `/context`、结构化输出或后续用量监控提供可信数据。

建议边界：

1. 将 provider 报告的 total/input usage 作为最近一次响应后的权威基线；
2. 在下一次模型响应前，只累计新 user/tool/reminder item 的本地估算；
3. provider 未返回 usage 时继续使用纯估算，不能中止会话；
4. 将 usage 完整性作为显式状态，避免把缺失误当成 0；
5. 扩展可选字段：`total_tokens`、`cached_input_tokens`、`reasoning_tokens`；
6. provider adapter 负责字段映射，chat state 只消费统一结构。

可参考的 Grok Build 边界：

- `xai-chat-state/src/actor/state.rs`：权威 total + `estimated_tokens_since_model`；
- `xai-chat-state/src/actor/mutations.rs`：记录模型 usage 后重置增量估算；
- `xai-grok-shell/src/session/acp_session_impl/sampler_turn.rs`：响应 usage 写回 chat state。

验收标准：

- provider usage 可校准下一轮自动压缩阈值；
- tool result 在两次模型响应之间会增加估算量；
- provider usage 缺失、部分字段缺失和全 0 均有独立测试；
- resume 后能恢复最近的权威 token 状态，或明确降级为重新估算；
- 三种 backend 对同一统一 usage 语义保持一致。

### NB-PARITY-003：hard-deny 权限规则与 workspace 写边界

优先级：高

当前证据：

- `crates/nanobuild-shell/src/session/tool_calls.rs` 中 `bypass()` 会直接放行；
- `crates/nanobuild-tools/src/permission.rs` 只有一次授权、accept-edits 和 bypass 状态；
- README 明确说明 absolute path 原样使用且没有 sandbox。

问题：

- `--bypass` 无法叠加永不允许的路径或命令；
- `write_file`、`search_replace` 和 bash 可以写出 workspace；
- `.env`、SSH key、云凭据和其他敏感文件没有统一 deny 入口；
- 即使工具层限制路径，bash 仍可能绕过工具层策略。

建议分两阶段实现。

阶段 A：通用权限规则引擎

```text
hard deny
    > ask
    > allow/remembered grant
    > builtin auto-allow
    > permission mode
```

- deny 在 `--bypass` 下仍然生效；
- 支持 tool name、路径和 shell command 规则；
- 默认写边界为 cwd/workspace，可显式增加额外 writable roots；
- 处理 canonical path、尚不存在文件、symlink parent 和 `..`；
- 对 read/list/grep 使用相同 deny 规则，避免读取敏感文件。

阶段 B：可选 OS sandbox

- macOS Seatbelt；
- Linux Landlock/bubblewrap/seccomp；
- sandbox 是额外强制层，不替代权限规则；
- 无法建立要求的安全边界时应 fail closed。

验收标准：

- `--bypass` 不能越过 deny；
- symlink 不能把 workspace 内路径重定向到外部敏感路径；
- shell、write、replace 对同一 workspace policy 结果一致；
- deny 的读取路径不会通过 grep/list 泄露；
- 取消和 permission prompt 现有行为保持不变。

### NB-PARITY-004：prompt 文件快照、rewind 与 fork 基础

优先级：高

当前证据：

- `nanobuild-chat` 只持久化 conversation item JSONL；
- 会话可以 resume 和 compact，但没有文件状态、prompt index 或 rewind marker；
- `/clear` 只能开始新会话，无法恢复之前某一轮的对话和代码。

建议：

1. 每个用户 prompt 分配稳定的 prompt index；
2. 首次读取或修改文件时记录 before snapshot，同一 prompt 内 first snapshot wins；
3. turn 结束时记录 after snapshot；
4. rewind 时先比较当前文件和 after snapshot；
5. 检测到用户/其他进程后续修改时拒绝静默覆盖，并展示冲突清单；
6. conversation rewind 与 file rewind 使用同一个提交点；
7. 先完成 `/rewind`，再以同一会话快照实现 `/fork`；
8. session persistence 增加 schema version，并保持旧 JSONL 可读取。

可参考的 Grok Build 边界：

- `xai-grok-workspace/src/session/file_state.rs`：before/after snapshot 与外部修改检测；
- `xai-grok-shell/src/session/helpers/replay.rs`：rewind marker 和 compaction checkpoint replay；
- `xai-grok-pager/docs/user-guide/17-sessions.md`：session directory、rewind 和 fork 用户语义。

验收标准：

- 新建、修改和删除文件均可恢复；
- 同一 prompt 多次修改同一文件只保存最初 before 和最终 after；
- rewind 不覆盖 after snapshot 之后的人工编辑；
- 中断、失败和后台任务仍会形成一致的 session checkpoint；
- compact 前后的 prompt index 和 rewind 目标稳定。

### NB-PARITY-005：按访问路径动态加载 `AGENTS.md`

优先级：中

当前证据：

- `crates/nanobuild-agent/src/prompt.rs` 只在渲染 system prompt 时扫描 cwd 到 git root；
- 运行中访问其他子树、绝对路径或 shell 切换目录后，不会发现新的目录级规则。

建议边界：

- 第一版只支持 `AGENTS.md`，不要默认扩展到所有厂商兼容文件；
- read/list/grep/write/replace 在首次访问新目录范围时触发规则发现；
- 新规则通过结构化 system reminder 注入；
- 同一路径、同一内容只注入一次；
- root -> leaf 排序，较深目录规则后出现；
- 规则文件本身受 read deny 和 workspace trust 约束；
- Claude/Cursor compatibility 作为独立配置开关后置。

验收标准：

- 首次访问具有局部 `AGENTS.md` 的目录时，在修改文件前注入规则；
- 重复访问不会重复消耗上下文；
- 目录层级优先级稳定；
- resume 后可重建已加载规则集合，或安全地重新发现；
- 外部目录不会绕过 trust/permission policy 注入任意提示词。

### NB-PARITY-006：权限预检后的安全并行工具执行

优先级：中

当前证据：

- `crates/nanobuild-shell/src/session/tool_calls.rs` 使用单个 `for` 循环串行完成预览、权限、执行和持久化；
- README 明确说明工具串行执行。

建议边界：

1. 参数解析、预览、权限请求和 deny 判断保持确定性的预检阶段；
2. 第一阶段只并行只读工具；
3. 后续允许独立写路径并行，相同写路径使用 per-path lock；
4. bash 默认视为有全局副作用，除非明确标记为可并行；
5. 结果以 call ID 配对，不能依赖完成顺序；
6. JSONL 可以按原始 tool-call 顺序提交，UI delta 可以按实时完成顺序展示；
7. 任一取消必须终止所有未完成 future，并为每个 call 写入完整 terminal result。

验收标准：

- 两个慢只读工具的批次耗时接近最大单项耗时，而不是总和；
- 同一文件的两个写调用不会交错；
- 完成顺序变化不会错配 tool result；
- permission deny、取消和持久化失败不会留下孤立 tool call；
- 现有 bounded output channel 和后台 bash 行为保持成立。

### NB-PARITY-007：Skills/MCP 扩展接口

优先级：中

建议分开实施，而不是一次引入完整插件系统。

Skills 第一阶段：

- 发现项目级和用户级 `SKILL.md`；
- 解析 name、description、触发范围和正文；
- 只把精简目录放入 system prompt，触发后再读取正文；
- 对名称冲突使用 scope-qualified name；
- 将 skill token 成本纳入上下文预算；
- 支持禁用和 ignore，但暂不实现 marketplace。

MCP 第一阶段：

- stdio transport；
- session 启动时读取 tools/list；
- MCP tool 通过现有 `ToolBridge` 注册；
- tool name 需要 server namespace；
- 统一复用 permission、取消、timeout 和 output cap；
- 大输出截断并提供落盘引用；
- project MCP 配置必须经过 trust；
- HTTP/SSE/OAuth 可后置。

验收标准：

- MCP 进程退出或超时不会终止 SessionActor；
- MCP 工具不能绕过 deny、sandbox 或 output cap；
- tool name 冲突可预测且有诊断；
- skills/MCP 变化能触发 tool/context token 预算刷新；
- 未配置扩展时启动耗时和现有行为基本不变。

### NB-PARITY-008：结构化 headless 输出与 ACP

优先级：条件性

只有当 nanobuild 计划接入 IDE、SDK、评测系统或长连接 Agent 服务时，才需要优先实施。

建议顺序：

1. 先增加稳定的 `--output-format json` / JSONL event stream；
2. 明确 session ID、turn ID、tool call、usage、stop reason 和 error schema；
3. 将内部 `SessionHandle` 事件转换放在独立 adapter；
4. 再实现 ACP stdio；
5. WebSocket/server mode 最后建设，并要求认证和连接恢复设计。

不建议为了“看起来像 Grok Build”直接引入 ACP。如果产品仍定位为本地 CLI，稳定的结构化 headless 输出已经覆盖大多数 CI 场景。

## 6. 暂不建议对齐的功能

以下功能价值存在，但不应排在本报告核心项之前：

- 完整全屏 TUI 和 Agent Dashboard；
- 子代理、personas、workflows 和 goal mode；
- Plan Mode 与独立 plan 文件；
- 跨会话 Memory；
- Hooks、Plugins、Marketplace；
- web/image/video generation 工具；
- 自动标题、全文 session search 和 usage dashboard；
- Claude/Cursor 全量配置兼容；
- 组织级策略、遥测和远程管理。

这些功能会显著扩大状态机、安全边界和持久化格式。应在 provider state、usage、安全规则和 rewind 稳定后，根据真实用户需求逐项引入。

## 7. 推荐实施阶段

### 阶段 A：协议与上下文正确性

- NB-PARITY-001 reasoning/opaque state；
- NB-PARITY-002 权威 usage；
- 补齐三种 backend 的 wire round-trip fixtures；
- 加入旧 JSONL 兼容测试和 compact 回归测试。

### 阶段 B：执行安全与恢复

- NB-PARITY-003 permission rule engine；
- workspace 写边界和 sensitive path deny；
- NB-PARITY-004 before/after snapshots；
- `/rewind`，随后 `/fork`。

### 阶段 C：规则和并发

- NB-PARITY-005 动态 `AGENTS.md`；
- NB-PARITY-006 并行只读工具；
- 在完整冲突测试后再开放独立写工具并行。

### 阶段 D：扩展与集成

- Skills；
- MCP stdio；
- 结构化 headless 输出；
- 根据 IDE/SDK 需求决定是否实现 ACP。

## 8. 验证矩阵

每个阶段都应执行：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
git diff --check
```

此外需要增加以下跨模块测试：

| 场景 | 需要覆盖的链路 |
| --- | --- |
| reasoning 往返 | SSE -> accumulator -> ConversationItem -> JSONL -> encoder |
| usage 校准 | provider usage -> chat state -> 新 tool result -> auto compact threshold |
| hard deny | config -> permission preflight -> bypass/accept-edits/headless |
| workspace escape | symlink、`..`、不存在文件、absolute path、bash |
| rewind | tool edit -> after snapshot -> external edit -> conflict handling |
| 并行工具 | permission -> concurrent dispatch -> call ID pairing -> cancel/persist |
| MCP | process lifecycle -> tool registration -> permission -> timeout/output cap |

## 9. 风险与约束

1. 对话类型扩展会影响所有 encoder、JSONL、compaction 和测试 fixture，必须作为一个完整契约修改，不能只改 sampler。
2. raw provider payload 可能包含敏感或很大的数据，需要大小限制、版本字段和日志脱敏。
3. 权威 usage 不是所有 provider 都提供，必须保留纯本地估算降级路径。
4. shell 很难仅靠字符串规则完全隔离；权限规则不能被描述成等价于 OS sandbox。
5. rewind 必须保护用户在 Agent turn 之后的外部修改，不能默认强制覆盖。
6. 工具并发会改变事件完成顺序，但不能改变 tool call/result 的逻辑配对和持久化确定性。
7. MCP、Skills 和动态规则都会增加 system/tool token，需要纳入压缩与 max-output 预算。

## 10. 最终结论

nanobuild 不需要成为 Grok Build 的缩小复制品。最合理的路线是保留当前“小型、通用、多 provider”的定位，只借鉴 Grok Build 已验证的状态和安全边界。

最高优先级应是：

```text
provider state 无损往返
    -> 权威 usage 校准
    -> hard deny 与 workspace 边界
    -> 文件快照和 rewind
```

完成这些基础契约后，再推进动态项目规则、工具并发和 Skills/MCP。ACP、子代理、Memory、Plugins 等应由明确的产品需求驱动，而不是为了表面功能对齐而引入。
