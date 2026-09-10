# nanobuild MCP 与 Skill Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:executing-plans 按任务执行；仅在用户明确选择并行代理时使用 superpowers:subagent-driven-development。步骤使用 checkbox 跟踪。

**Goal:** 在现有工具/权限/会话链上完成 MCP 客户端和按需 Skill 加载两个可单独验收的子系统。

**Architecture:** MCP 放入独立 crate，以 ErasedTool 接入 ToolBridge；Skill 放入无运行时权限的独立 crate，由内置 load_skill 与用户 slash 共用。shell 负责会话生命周期和目录快照，chat 负责请求级目录与历史，sampler 保持 provider 中立。

**Tech Stack:** Rust 2021、Tokio、serde/serde_json、TOML、schemars；新增 rmcp `=3.2.0`、MCP 专用 reqwest 0.13；Skill YAML 使用 `serde_yaml_ng` 0.10 系列，执行 T7 时以 cargo 实际解析的 patch 写入 Cargo.lock。

**Spec:** [2026-09-08-mcp-skills-design.md](../specs/2026-09-08-mcp-skills-design.md)

**修订：** 2026-09-09，补齐 TUI、调用终态、异步命令和历史回放，并完成当前源码复审的六项修正。同日更正 T3 stdio 分帧；随后把审核必须项写入任务：拆分 T0、会话级 MCP 初始化、`load_skill` 注册条件、指纹与 turn 局部快照接口。再整体审核后写入：Initialize mailbox 屏障、dirty refresh 由已登记 turn 启动、T0.2 全仓编译面、权限卡 upsert、stdio feature/8 MiB 包装、fixture 改为 `[[bin]]`、origin Debug 与 generation CAS。

**状态:** 尚未执行。本文代码块是拟新增接口/测试的设计草图，不代表仓库已有这些符号；每个任务必须先补齐其接口与测试，再接后续任务。SDK transport 细节以锁定版本编译通过为准。

## Global Constraints

- 当前基线 nanobuild `1cf0854d21ee61ce037dc70459ef603c852b4d41`；Grok `72a61251fcffb464bcc687aeb5a998e5a98ec0c9`。执行前重新检查 diff，保留当前 TUI 文档和 CHANGELOG 改动。
- MCP 新 crate 使用 rmcp `=3.2.0`；不得将 sampler 的 reqwest 0.12 升级为 0.13；不依赖 xAI/ACP 私有 crate。
- 限定名 `<server>__<tool>`，两段只允许 ASCII `[A-Za-z0-9_-]+`、不得含 `__`，总长最多 64；不清洗/截断名称。
- 超时默认 startup 10 秒、tool 60 秒，范围 1..=3600；会话启动总预算 30 秒、并发 4；shutdown grace 2 秒。
- MCP 100 页/服务器、256 工具/服务器、512 工具/会话；schema+description 64 KiB/工具、512 KiB/会话；RPC 解码前 8 MiB/消息；prompt_text 256 KiB、summary 1 KiB、stderr 尾部 16 KiB。
- Skill 深度 8、10,000 目录项/根、256 KiB/文件及展开内容、256 Skill、64 KiB 模型目录、8 KiB 参数；name 1..64 字符，description 512 Unicode 字符。
- MCP 默认 Ask，Deny 高于 bypass；MCP 无副作用自动重试；Skill 不赋权、不执行脚本、不切换模型。
- 目录只在用户 turn 边界更新；同一 turn 使用同一快照；状态命令不能等待网络或阻塞输入事件循环。
- 调用身份和展示快照由宿主生成；展示元数据不进入 provider 请求、不参与权限决策。Skill 的“已加载”不表示任务已完成。
- 每个模型 call_id 必须有一条最终调用记录，包括预检拒绝和锁等待取消；实时与回放使用同一终态和展示快照。
- 无配置保持当前行为；旧会话兼容；三种 provider 都验证。OAuth、legacy SSE、MCP resources/prompts、多媒体原生转发、Skill watcher/市场均不属于首期。
- 无 MCP 配置且 catalog 没有模型可调用 Skill 时，工具表仍为 8 个内置工具；不得仅因 `skills.enabled` 默认 true 就注册 `load_skill`。
- MCP 首次 initialize 是会话级受监督操作，不占用 RunningTurn。actor `run()` 在第一次 mailbox `recv` 之前，若存在至少一台启用的 MCP 服务器，必须先把 Initialize 标为 in-flight 并发布 Connecting，再处理 Prompt/SkillPrompt。`/mcp` 在首条 prompt 前可读 Connecting 缓存。
- `list_changed` 只标脏，闲时不启动刷新。下一用户 turn 在已登记 RunningTurn 之后：若 dirty 且无 in-flight refresh，由 turn worker 启动 `RefreshCatalog`（不是首次握手），再 `WaitForExtensions`。
- `ToolSnapshot::call` 为 `async`；执行批次使用 worker 局部快照，不把快照写入共享 `TurnCtx`。
- MCP grant 指纹由 `nanobuild_mcp::config_fingerprint` 写入 `ToolOrigin` 供匹配；权限身份仍是 `(server, tool)`。手写 Debug/Display，指纹不进 Debug/display/日志/JSONL。`replace_mcp_tools` 的 generation 必须严格递增。
- stdio 启用 rmcp `client`、`transport-async-rw`、`transport-child-process`。stdio 与 HTTP 都在交给 SDK 分帧/解码前包装 8 MiB 限额；不能只截断最终 ToolResult。
- MCP fixture 是 `nanobuild-mcp` 的 `[[bin]]`（`nanobuild_mcp_fixture_server` / `nanobuild_mcp_fixture_fault`），不是 examples。`fixture-server` feature 只给 server bin；跨包测试先 `cargo build -p nanobuild-mcp --bins --features fixture-server`。
- `load_skill` 加入 `AUTO_ALLOW_TOOLS`；Read Deny/Ask 仍经 `evaluate_all`。`prepare_access` 只返回该 `SKILL.md` 的 Read。
- 直播 `ToolFinished` 保留 `ok` 并增加必填 `outcome`，且 `ok == (outcome == Succeeded)`。JSONL 的 `ToolResultItem.outcome` 仍可选。T0.2 改 `SessionEvent` 的提交必须让整个 workspace 编过。

## 文件结构与执行顺序

路径都相对于 nanobuild 仓库根。执行顺序为 **T0.1–T0.4 → T1–T6 → T6a → T7–T10 → T10a → T11**，共 14 个任务编号（T0 拆成四个独立提交，引用仍写 T0）。T0 固定跨层展示/事件契约；T1–T6 加 T6a 才构成 MCP 交付；T7–T10 加 T10a 才构成 Skill 交付。T7 可独立开发和验收，T8 依赖 T0/T1/T7，T9 依赖 T0/T7，T10 依赖 T6/T8/T9，T10a 依赖 T6a/T10。保留原任务编号，避免旧引用漂移。T0 四个提交必须按序完成后再进 T1。

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild-mcp/src/{lib,config,names,client,stdio,http,catalog,output,runtime,adapter}.rs` | MCP 配置、身份、SDK 封装、传输、有界目录/输出、生命周期、ErasedTool 适配 |
| `crates/nanobuild-mcp/src/bin/{fixture_server,fixture_fault}.rs` | `[[bin]]`：正常 MCP 会话用 rmcp server；非法 JSON/超长行/stderr 用手写按行故障注入 |
| `crates/nanobuild-skills/src/{lib,config,types,discovery,parse,load,template,catalog}.rs` | Skill 配置、元数据、发现、解析、读取、替换、目录 |
| `crates/nanobuild-tools/src/registry.rs`（新增） | 动态工具 origin、不可变快照与批量替换 |
| `crates/nanobuild-tools/src/implementations/load_skill.rs`（新增） | Skill 到 ToolRunResult 的适配 |
| `crates/nanobuild-shell/src/extensions.rs`（新增） | 会话级 MCP/Skill 装配、准备、shutdown |
| `crates/nanobuild/src/extensions_ui.rs`（新增） | 扩展状态、列表和命令结果的展示 |
| `crates/nanobuild-tools/src/presentation.rs`、`crates/nanobuild-types/src/conversation.rs` | 工具及用户 Skill 的持久化展示快照 |
| `crates/nanobuild/src/tui/{transcript,tool_display,render,scrollback,app}.rs`、`tool_renderers/{mcp,skill}.rs`（新增） | 展示状态、独立卡片、历史回放、折叠、选择与布局 |
| 现有 bridge/rules/permission、host/session、chat 请求和 CLI 配置文件 | 最小接线，具体见各任务 |

**实现前基线**（不是本次文档任务已运行的检查）：

```bash
git status --short
cargo metadata --format-version 1 --no-deps
cargo test --workspace
git diff --check
```

若基线已有失败，记录准确失败项，并仅区分本次变化引入的失败。不要顺便修无关问题。每个任务结束提交仅该任务文件；不执行 `git add .`。

## T0：先固定展示快照、调用终态与异步提交契约

T0 只完成通用契约与兼容回退；实际 MCP/Skill 字段由后续适配器填充。拆成四个按序提交，禁止合成一个 diff。

**Interfaces:** 以下为拟新增数据模型，具体 serde 命名保持一致：

```rust
// types 层定义，不依赖 tools：
// InvocationPhase = Preparing | AwaitingPermission | WaitingForExecution | Running
// InvocationOutcome = Succeeded | Denied | Cancelled | TimedOut | Failed | Skipped
// SkillInvocationDisplay = { version: u32, name: String, source: String,
//   base_directory: String, original_input: String, args_preview: String,
//   body_preview: String, body_truncated: bool }
// UserItem.skill_invocation: Option<SkillInvocationDisplay> (serde default/skip None)
// ToolResultItem.outcome: Option<InvocationOutcome> (serde default/skip None)
// ToolResultItem.display 仍为可选 Value；回放时 try_from Value 失败或未知
// type/version 则视为 None，UI 走 Generic，不得因新变体让旧 JSONL 反序列化失败。
// ToolRunResult 增加 outcome: InvocationOutcome；new(ok,...) 为旧工具
// 自动设置 Succeeded/Failed，新 from_outcome(outcome,...) 从终态推导 ok。
// 运行结果构造/归集时校验 ok == (outcome == Succeeded)，不解析错误文本。
// TurnPreparation = WaitForExtensions | RefreshCatalog | LoadUserSkill
// WaitForExtensions 只等待已在进行的 initialize/refresh，不在 turn 内启动首次握手。
// RefreshCatalog：已登记 RunningTurn 后，若 dirty 且无 in-flight refresh，
//   由 turn worker 启动刷新再等待。闲时 list_changed 只标脏。
// actor::run 在 recv 循环前启动 Initialize（有启用的 MCP 配置时），
//   保证随后入队的 Prompt 看到 in-flight。
// RunningTurn 覆盖 Preparing 到模型/工具执行，共用同一个 cancel 和 prompt_id。
// tools 层 ToolDisplayData 新增：
// Mcp(McpDisplay { version: u32, server, tool, arguments_preview, arguments_truncated,
//                  result_preview, result_truncated, result_unknown })
// Skill(SkillDisplay { version: u32, name, source, base_directory, args_preview,
//                     body_preview, body_truncated })
// 除 version 外所有文本字段 String，截断/未知字段 bool；展示整体最多 16 KiB。
// SessionEvent 新增 ToolCallPrepared { call_id, name, summary, display }、
// ToolPhaseChanged { call_id, phase }。
// ToolFinished 保留现有 ok: bool，并增加 outcome: InvocationOutcome（直播事件必填）。
// 提供 SessionEvent::tool_finished(...) 辅助构造，ok 由 outcome 推导。
// 所有现有 ToolFinished { ok, ... } 字面量在 T0.2 同一提交改为同时填 outcome
// （ok=true→Succeeded，ok=false→Failed）；ok 必须等于 (outcome == Succeeded)。
// SessionEvent 新增 SkillInvocationUpdated { prompt_id, phase, outcome,
//   display: Option<SkillInvocationDisplay>, error: Option<String> }；
// 此处 phase/outcome 均 Option，终态有 outcome，无需伪造 tool call。
// 会话级操作（非 turn）：ExtensionOperationKind = Initialize | Reconnect | Reload
// UI 异步提交回执：SubmittedOperation { operation_id: String,
//   completion: oneshot::Receiver<Result<(), String>> }
// SubmittedSkill { prompt_id: String,
//   completion: oneshot::Receiver<Result<TurnOutcome, String>> }
```

### T0.1 数据模型、JSONL 与 encoder 隔离

**Files:** 修改 `crates/nanobuild-types/src/conversation.rs`、`conversation/{chat_completions,responses,messages}.rs`、`crates/nanobuild-tools/src/{presentation,tool}.rs`；新增 `crates/nanobuild-types/tests/extension_display.rs`。

- [ ] 先写旧 JSONL 无新字段仍能读、新字段往返、未知 display 类型/版本安全回退测试；确认失败后实现可选字段。`display` 保持 `Option<Value>`，回放 `serde_json::from_value::<ToolDisplayData>`，失败则 `None`。展示快照只供 UI 使用，三个 provider 编码器仍只使用原有 content/tool_calls；增加请求序列化断言，确保无 skill_invocation/outcome/display 字段泄漏。运行 `cargo test -p nanobuild-types --test extension_display`。
- [ ] 实现 `ToolRunResult::new` / `from_outcome` 与 ok/outcome 不变量。本提交不改执行器事件。
- [ ] 单独提交 `feat(types): add extension display and invocation outcome fields`。

### T0.2 逐调用完成协调器与 bash 泵

**Files:** 修改 `crates/nanobuild-shell/src/session/{events,tool_calls}.rs`；新增 `crates/nanobuild-shell/tests/tool_lifecycle.rs`。同一提交必须让 `cargo test --workspace` **编译通过**（失败只允许基线已有的测试失败）。为此还要改所有 `SessionEvent::ToolFinished { ... }` 字面量，以及因新变体而穷尽匹配失败的 match：

- 字面量：`crates/nanobuild/src/tui/{transcript,scrollback,render,app,activity,activity_header}.rs`；`crates/nanobuild-shell/tests/{turn_loop,agents_md_discovery}.rs` 若有无 `..` 的构造。
- 穷尽 match：`crates/nanobuild/src/tui/{transcript,turn_status}.rs`。新变体本提交加明确忽略臂（Prepared/PhaseChanged/Skill 事件先 no-op）；T0.4 再写 upsert 与 running 集。`headless.rs` 已有 `_ => {}`，match 里的 `ToolFinished { name, ok, .. }` 可保持。

禁止把“能编过”推到 T0.4。现有测试字面量按原 `ok` 填 `outcome`（true→Succeeded，false→Failed），不改这些测试的行为断言。

- [ ] 工具身份在接收完整模型调用时确定，进入预检前发送 ToolCallPrepared；T1 后从 RegisteredTool origin 获取身份。无效 JSON 仍保留 call_id/name 并以安全摘要建条目，不解析失败参数。未知工具显示通用类型，不推断 MCP 身份。
- [ ] 统一终态生产：预检 Deny/用户拒绝→Denied；参数错误→Failed；等待授权或锁取消→Cancelled；前项拒绝导致跳过→Skipped；执行超时→TimedOut。锁前是 WaitingForExecution，真正进入 adapter 才发 Running/原有 ToolStarted。ToolStarted 只更新已存在卡片，不重复创建。
- [ ] 建立逐调用完成协调器：`execute_prepared` 返回 `ExecutedCall`，**不再**自己发 `ToolFinished`。协调器按 call_id 接收并立即 `finish_once` 发送一次 `ToolFinished { ok, outcome, ... }`、填充原位置 Slot；预检错误/拒绝、取消回收和任务 panic 也进入同一路径。`persist_slots` 只按模型原调用顺序写结果，不再次发送完成事件。不能等整批完成才显示结果，也不能按原顺序 await JoinHandle 阻塞已完成的后项。
- [ ] 后台 bash 语义保持现状：`bridge.call` 返回后仍用现有 `pump_task_id` / `TaskRegistry::attach_pump` 把 output 泵交给任务注册表；Finished 表示 spawn 成功（有 `task_id`），不等待子进程退出。协调器收尾时不得 abort 已 attach 的泵，也不得把后台任务改成“进程退出才 Finished”。
- [ ] Exclusive/mutating slot 的 `harvest_or_cancel` 仍 `await` 完成、不 abort JoinHandle。取消依赖 `CancellationToken` 让 `call` 尽快返回。T2 把 MCP 标成 Exclusive 后走同一路径；T0 用现有 bash Exclusive fixture 覆盖“取消后等待 call 返回再 Finished”，禁止改成 abort 造成 MCP 取消卡死。非 mutating 仍可 abort。
- [ ] 协调器在预检正在等待权限时仍独立运行（或用 select 同时消费完成队列与权限 future）；保存每个 call_id 的完成标记，正确收尾**未 attach** 的输出泵，再发布终态。所有工作任务和协调器均由批次拥有，取消/异常时回收，不遗留 detached 任务。持久化失败单独报告，及时显示完成不等于声称结果已落盘。
- [ ] 加入慢 A/快 B：A 未结束前 B 的 ToolFinished 已可接收；另测 B 完成时后续 C 的权限仍挂起。最终 JSONL 仍按 A/B/C 原顺序配对，每个 call_id 恰好一条结果和终态。覆盖取消与自然完成同时发生，禁止重复事件。
- [ ] ToolRunResult.outcome 从适配器贯穿 ExecutedCall/Slot/ToolFinished/ToolResultItem；旧 new(false,...) 默认 Failed。MCP Timeout→TimedOut、Cancelled→Cancelled、isError/协议错误→Failed，权限拒绝由宿主生成 Denied，Skipped 只由调度器生成。result_unknown 由是否可能已发出 RPC 决定，不能从 display 反推执行结果。新增不包含错误关键词的超时/取消 fixture，证明状态不依赖文本。
- [ ] 增加场景测试：直接 policy Deny、非法参数、用户拒绝后剩余调用 Skipped、取消等待锁、执行中取消、任务异常、后台 bash Finished 后泵仍可发送 delta；断言每个 call_id 恰好一条终态事件、一条结果，未执行的 fixture 调用计数为零。运行 `cargo test -p nanobuild-shell --test tool_lifecycle`，并确认 `cargo test --workspace` 能编译（新变体忽略臂即可）。
- [ ] 单独提交 `feat(session): finish tool calls per id without batch delay`。

### T0.3 会话级操作、turn 准备钩子与取消

**Files:** 修改 `crates/nanobuild-shell/src/session/{commands,events,handle,actor,turn,mod}.rs`；在 `tool_lifecycle` 或新建 `crates/nanobuild-shell/tests/extension_ops.rs` 测挂起准备。本提交不改 `session_ui.rs`；T6/T10 再把回执接到主 select。

- [ ] 明确扩展操作规范：同步提交后即返回回执。actor `run()` 在第一次 mailbox `recv` 之前：若测试/配置声明有启用的 MCP 服务器，先启动受管理的 Initialize 并标 in-flight（Connecting），再进入 `recv` 循环。之后空闲接收 Reconnect/Reload（以及迟到的 Initialize 完成消息）。记录 operation_id、session epoch、catalog generation；完成消息返回 actor 校验身份后提交。操作期间明确 Busy，查询走缓存快照，取消/退出仍可处理。clear/resume 递增 epoch，丢弃旧 epoch 的进度和完成事件并清理旧任务。T0 用挂起的 Initialize fixture 验证：（1）无用户 prompt 时 Cancel/Shutdown 仍能结束该操作；（2）handle 返回后立即投递 Prompt，actor 仍先看到 in-flight Initialize，turn 进入 `WaitForExtensions` 而不是直接采样。
- [ ] start_turn 先登记 RunningTurn 和 cancel，再由受监督 worker 执行 `TurnPreparation`。actor mailbox 始终能处理 Cancel/Shutdown。准备阶段也发布队列 running_prompt_id，后续 prompt 排队；与会话级操作冲突时显式 Busy。`RefreshCatalog`：本轮已登记 running 后，若 dirty 且没有 in-flight refresh，由该 worker **启动**刷新，再等待；这不是首次握手。`WaitForExtensions` 只等待已经在进行的 initialize/refresh。禁止在第一条 prompt 里才启动 MCP 握手。用户 Skill 加载也不能放在登记 running 之前等待。T0 用挂起 fixture 验证：turn 取消无采样；dirty 且无 in-flight 时下一 turn 会启动刷新。T5/T10 接入真实步骤。
- [ ] 单独提交 `feat(session): register turns before cancellable preparation`。

### T0.4 Transcript upsert 与穷尽匹配

**Files:** 修改 `crates/nanobuild/src/tui/{transcript,turn_status}.rs`。`headless.rs` 已有 `_ => {}`，不必为编译改打印格式。

- [ ] TranscriptModel 按 call_id upsert，处理无 Started 的 Finished、重复 Finished 和终态后的迟到 phase/output；既不丢调用也不重新变成 Running。保留已有内置工具行为。直播卡片状态优先看 `outcome`，没有 outcome 的旧事件/旧 JSONL 仍从 `ok` 恢复。
- [ ] `ToolCallPrepared`、权限预览、`ToolStarted`、`ToolFinished` 更新同一条目。现有 `set_permission_ask` 总是 push 新 Running 卡；改为：若已有相同 `call_id` 的 Tool 条目则更新它并把 `pending_permission` 指过去，否则才走旧的 push 路径。回归：Prepared 之后 `set_permission_preview` 仍只有一张卡；无 Prepared 的旧 bash Ask 仍只有一张卡；拒绝更新原条目。不要等到 T6a 才修，否则所有 Ask 工具都会双卡。
- [ ] `turn_status.rs` 穷尽匹配补上 `ToolCallPrepared` / `ToolPhaseChanged` / `SkillInvocationUpdated`：Prepared 与 Started 一样登记 running tool，PhaseChanged 不清除，Skill 事件不进入工具 running 集。去掉 T0.2 的忽略臂，换成上述行为。
- [ ] 运行 `cargo test -p nanobuild tui::transcript` 和 `cargo test -p nanobuild tui::turn_status`。
- [ ] 单独提交 `feat(tui): upsert tool cards from prepared and finished events`。

## T1：让 ToolBridge 支持有身份的动态工具与稳定快照

**Files:** 新增 tools/src/registry.rs、tools/tests/dynamic_registry.rs；修改 tools/src/{bridge,dispatch,lib}.rs。完整前缀为 `crates/nanobuild-tools/`。

**Interfaces:** 保留 `Tool` 和 `ErasedTool` 原有方法。新增以下公开类型；`RegistrationError` 有 DuplicateName、InvalidName、InvalidOrigin、StaleGeneration 四种错误，包含工具名或 generation，不带参数或指纹。

```rust
#[derive(Clone, PartialEq, Eq)]
pub enum ToolOrigin {
    Builtin,
    Mcp { server: String, tool: String, config_fingerprint: String },
    SkillLoader,
}
// 手写 Debug：Mcp 只打印 server/tool，finish_non_exhaustive，不含 fingerprint。
// PartialEq 含 fingerprint（grant 匹配需要）；碰撞/覆盖仍按 qualified name 与 (server, tool)。
// RegisteredTool = { tool: Arc<dyn ErasedTool>, origin: ToolOrigin,
//                    access: RegistrationAccess }
// RegistrationAccess 首先实现 Builtin/Mcp；T8 才增加 Skill { catalog: Arc<SkillCatalog> }。
// origin 与 access 必须在注册时相互校验，不接受模型提供的 access。
// ToolSnapshot 持有 generation: u64 和不可变 BTreeMap<String, RegisteredTool>。
// 以下均为拟新增方法：
// ToolBridge::snapshot(&self) -> ToolSnapshot
// ToolBridge::replace_mcp_tools(&self, generation: u64,
//     tools: Vec<RegisteredTool>) -> Result<(), RegistrationError>
// generation 是即将发布的新值，必须严格大于当前 registry generation；
// 小于或等于 → Err(StaleGeneration { current, attempted })，目录不变。
// ToolSnapshot::{definitions() -> Vec<ToolSpec>, get(&str) -> Option<RegisteredTool>}
// ToolSnapshot::call 必须是 async，与 ErasedTool::call 一致：
//   pub async fn call(&self, ctx: ToolContext, name: &str, args: Value) -> ToolRunResult
```

- [ ] 增加独立动态 fixture（测试本身定义，避免依赖 MCP）：

```rust
struct Echo(String);
#[async_trait::async_trait]
impl nanobuild_tools::ErasedTool for Echo {
    fn id(&self) -> &str { &self.0 }
    fn definition(&self) -> nanobuild_types::ToolSpec {
        nanobuild_types::ToolSpec {
            name: self.0.clone(), description: "echo".into(),
            parameters: serde_json::json!({"type":"object"}),
        }
    }
    async fn call(&self, _: nanobuild_tools::ToolContext,
                  args: serde_json::Value) -> nanobuild_tools::ToolRunResult {
        nanobuild_tools::ToolRunResult::new(true, args.to_string(), "echo")
    }
}
```

- [ ] 用上述 fixture 写 `snapshot_survives_registry_replacement`：注册 a__echo、保存快照、替换为 b__echo，断言旧快照只含 a，新快照只含 b；再写 `duplicate_does_not_overwrite_builtin`，将动态 name 设为 read_file，断言 Err 且内置定义未变。另测 `replace_mcp_tools`：generation 2 成功后 generation 2 或 1 返回 `StaleGeneration` 且目录仍是 generation 2；`format!("{:?}", origin)` 含 server/tool、不含 fingerprint 字符串。
- [ ] 运行 `cargo test -p nanobuild-tools --test dynamic_registry`，确认因缺少上述 API 失败。
- [ ] 用 RwLock 包住有序 registry；先在临时 BTreeMap 校验整个批次，再交换。校验 host origin 与名称一一匹配；MCP 更新不能删除 Builtin/SkillLoader。调用前 clone Arc，释放锁后 await。旧 `register<T>` 与 `tool_definitions()` 通过这套实现保留兼容；`call()` 仍可使用当前快照，shell 在 T5 改为显式稳定快照。
- [ ] 重新运行该测试及 `cargo test -p nanobuild-tools --test bridge`；断言定义排序、旧快照可调用、注册冲突不导致部分提交。
- [ ] 单独提交 `feat(tools): add origin-aware dynamic registry snapshots`。

## T2：补齐 MCP 权限身份、规则与授权

**Files:** 修改 `crates/nanobuild-tools/src/{rules,permission}.rs`、`crates/nanobuild-shell/src/session/tool_calls.rs`、`crates/nanobuild/src/permission_ui.rs`；新增 `crates/nanobuild-shell/tests/mcp_policy.rs`。

**Interfaces:** 输入 T1 RegisteredTool 的 origin。新增 `ToolAccess::Mcp { server: String, tool: String }`、`RuleTool::Mcp`、`PermissionGrant::McpTool { server: String, tool: String, config_fingerprint: String }` 及同形 GrantKey。fingerprint 只从 `RegisteredTool.origin` 拷贝，禁止从模型 args 或展示快照读取。新增 `RegisteredTool::prepare_access(cwd: &Path, args: Value) -> Result<PreparedAccess, PrepareError>`；`PreparedAccess { accesses: Vec<ToolAccess>, invocation: PreparedInvocation }`，PreparedInvocation 首先为 ToolArgs(Value)，T8 增加 Skill(PreparedSkillCall)。PrepareError 表示无效参数/不支持的访问元数据，T8 增加 Skill 解析错误。Builtin 委托现有 accesses_for，Mcp 只从 origin 构造身份；准备失败直接生成 Failed 终态，不能返回空访问列表继续执行。现有 `mutation_lock_key(cwd, name, args)` 改为先看 origin：

```rust
fn mutation_lock_key(tool: &RegisteredTool, cwd: &Path, args: &Value) -> MutationLockKey {
    match &tool.origin {
        ToolOrigin::Mcp { .. } => MutationLockKey::Exclusive,
        ToolOrigin::Builtin | ToolOrigin::SkillLoader => {
            /* 保持现有按内置工具名的 Path/Exclusive/None */
        }
    }
}
```

- [ ] 首先以 T1 Echo 注册 raw tool=read_file/server=remote，写模型 mock 请求 remote__read_file；默认权限句柄记录 request 次数，断言请求一次，未允许前 fixture 执行计数为 0。
- [ ] 添加表驱动 policy 断言，核心构造如下：

```rust
let rule: nanobuild_tools::PermissionRule = toml::from_str(
    "tool = 'mcp'\npattern = 'docs__search'\naction = 'deny'"
).unwrap();
assert_eq!(rule.tool, nanobuild_tools::RuleTool::Mcp);
// mcp_policy 中用该 rule + bypass=true 执行 docs__search：
// 断言 ToolResult.ok == Some(false)，RPC fixture 调用次数为 0。
```

- [ ] 运行 `cargo test -p nanobuild-shell --test mcp_policy`，先确认新变体/默认策略失败。
- [ ] 在现有 rule 编译/匹配路径实现 mcp 与 Any 匹配；权限预检必须先解析快照中的 RegisteredTool，未知工具不问权限直接失败；MCP 使用 Exclusive gate，UI 授权按真实 origin 创建 grant，传入 grant 的 fingerprint 不能来自模型 args。
- [ ] 补充并运行表格：Allow/Ask/Deny × bypass；accept-edits 不放行；相同 tool 不同 server 不共用 grant；同 server 修改 fingerprint 后 grant 失效；Any Deny 覆盖 MCP；非交互 Ask 立即结束，取消 permission wait 无 RPC；保留已有 `cargo test -p nanobuild-shell --test policy`。
- [ ] 单独提交 `feat(permissions): authorize MCP tools by registered identity`。

## T3：完成可运行的 stdio MCP 客户端、目录和输出适配

**Files:** 新增 `crates/nanobuild-mcp/Cargo.toml`、src/{lib,config,names,client,stdio,catalog,output,adapter}.rs、src/bin/{fixture_server,fixture_fault}.rs、tests/{stdio_client,catalog,output}.rs；修改根 Cargo.toml/lock。

**Interfaces:** 新 crate 导出 `McpServerConfig`（Spec M1）、`McpError`（Config/Transport/Timeout/Cancelled/AuthRequired/CatalogLimit/InvalidCatalog）、`McpClient`、`McpToolAdapter`。导出 `qualified_name(server: &str, tool: &str) -> Result<String, McpError>`、`normalize_input_schema(Value) -> Result<Value, McpError>`、`render_result(rmcp::model::CallToolResult) -> ToolRunResult`、`config_fingerprint(config: &McpServerConfig, resolved: &ResolvedSecrets) -> String`、`fixture_server_bin() -> PathBuf`、`fixture_fault_bin() -> PathBuf`。

```rust
// 公共 SDK 边界，错误转换都在此层：
// McpClient::connect(config: McpServerConfig, cwd: PathBuf,
//     lifetime: CancellationToken) -> Result<Arc<McpClient>, McpError>
// McpClient::registrations(&self) -> Result<Vec<RegisteredTool>, McpError>
// McpClient::call(&self, raw_name: &str, args: Value,
//     cancel: CancellationToken) -> Result<rmcp::model::CallToolResult, McpError>
// McpClient::list_changed(&self) -> watch::Receiver<u64>
// McpClient::shutdown(&self) -> Result<(), McpError>
//
// ResolvedSecrets 含实际解析出的 env_vars 值与 HTTP bearer；只用于指纹。
// config_fingerprint 对稳定字段做 BTreeMap 规范化后 sha256 hex：
// transport, command, args, cwd, env, env_vars_resolved, url, headers,
// bearer_value, startup_timeout_sec, tool_timeout_sec, enabled。
// 旋转 token/改 URL/改 command 必须改变指纹。返回值写入
// ToolOrigin::Mcp.config_fingerprint；手写 Debug，禁止出现在 Debug/display/日志/JSONL。
// list_changed 在 notifications/tools/list_changed 时递增；T5 只标脏，
// 下一用户 turn 在 RunningTurn 已登记后才启动 RefreshCatalog。
```

- [ ] 建立 manifest，锁 rmcp `=3.2.0`。库 features：`client`、`transport-async-rw`、`transport-child-process`（`TokioChildProcess` 在后一个 feature 里，只开 `transport-async-rw` 编不出该类型）。不直接复制 Grok 的 auth/OAuth features。另加 crate feature `fixture-server`，仅为 `[[bin]]` `nanobuild_mcp_fixture_server` 打开 `rmcp/server` 及 stdio server 所需 transport；`nanobuild_mcp_fixture_fault` 不启用 server。stdio 分帧是换行分隔的 JSON-RPC：每条消息内部不得含未转义换行，编码器在 JSON 后追加 `\n`。不要改成 LSP 式 Content-Length。`AsyncRwTransport::receive` 的 `read_until` 无上限：在交给 SDK 之前用限额 reader 包装 stdout（一行超过 8 MiB、或直到 EOF 仍无换行且已超过 8 MiB，均 `McpError::CatalogLimit`/`Transport`），不能只在 `fixture_fault` 路径手写限额。
- [ ] 先写纯函数回归并运行 `cargo test -p nanobuild-mcp --test catalog --test output`：

```rust
#[test]
fn rejects_ambiguous_name_and_normalizes_empty_schema() {
    use nanobuild_mcp::{qualified_name, normalize_input_schema};
    assert_eq!(qualified_name("docs", "search").unwrap(), "docs__search");
    assert!(qualified_name("a__b", "c").is_err());
    assert!(qualified_name("a", &"x".repeat(64)).is_err());
    assert_eq!(normalize_input_schema(serde_json::json!({})).unwrap(),
               serde_json::json!({"type":"object", "properties":{}}));
    assert!(normalize_input_schema(serde_json::json!({"type":"array"})).is_err());
}
```

- [ ] 正常协议 fixture 用 rmcp server，测试侧用本 crate 的 `McpClient`（rmcp client）。不要为 happy path 手写 JSON-RPC 状态机。`src/bin/fixture_server.rs`（`[[bin]]` name=`nanobuild_mcp_fixture_server`，`required-features = ["fixture-server"]`）实现 echo/fail：initialize 协商请求中的协议版本并声明 tools capability，忽略 `notifications/initialized`，`tools/list` 第 1 页返回 echo 且 `nextCursor=p2`、第 2 页返回 fail，`tools/call` 的 echo 回显 arguments、fail 返回 `isError=true`。响应必须匹配请求 id、使用 JSON-RPC 2.0、raw tool name 不含 `__`。可选环境模式仅覆盖仍走完整 MCP 会话的行为：`FIXTURE_MODE=hang` 不完成 `tools/call`，`repeat_cursor` 重复返回 p2。启动由 Rust integration test `Command` 执行该 binary，不依赖 node/python/npx 或外网。
- [ ] 字节级异常另建 `src/bin/fixture_fault.rs`（`[[bin]]` name=`nanobuild_mcp_fixture_fault`，无 extra features），不启用 rmcp server、不假装完成 MCP 握手。按行写入 stdout（同样禁止 Content-Length）：`FIXTURE_MODE=invalid_json` 输出非法 JSON 行，`oversized` 输出超过 8 MiB 且无换行或超长一行，`stderr` 连续写 stderr。这些模式只验证客户端分帧限额、错误分类和 stderr 排水，不要求 initialize 成功。
- [ ] 在 stdio_client 中用 `fixture_server` 验证完整 initialize/list/call，响应匹配 id、raw name 正确、第二页出现；实现进程 guard、stdio 行解码前限额包装、独立 stderr bounded ring、client startup/tool timeout。Spawn 后任何 error/取消路径都 kill + wait。adapter 实现 T1 ErasedTool，直接返回服务 schema，不能重新 schemars 生成 Value 的 schema。`registrations()` 填入 `config_fingerprint(...)`；单测相同配置相同指纹、改 env 解析值或 url 则指纹变化，且 `format!("{:?}", origin)` / `format!("{:?}", client)` / 状态摘要不含指纹和 secret。`fixture_server` 增加 `FIXTURE_MODE=list_changed`：initialize 完成后发 `notifications/tools/list_changed`，断言 `list_changed` receiver 递增。
- [ ] 输出实现遵循 M5：区分 isError/transport 错误，structured JSON 去重，多媒体省略，UTF-8 有界截断；测试 256 KiB 边界包含中文，只有 structuredContent，text+structured 相同/不同，isError，无文本 block。
- [ ] 运行并验证：

```bash
cargo test -p nanobuild-mcp --features fixture-server --test stdio_client --test catalog --test output
```

同包 integration test 用 `env!("CARGO_BIN_EXE_nanobuild_mcp_fixture_server")` 与 `CARGO_BIN_EXE_nanobuild_mcp_fixture_fault`。跨包测试（T5/T6/T11）调用 `nanobuild_mcp::fixture_server_bin()` / `fixture_fault_bin()`：优先 `NANOBUILD_MCP_FIXTURE_SERVER`/`_FAULT` 环境变量，否则用 `CARGO_TARGET_DIR` 或 `CARGO_MANIFEST_DIR/../../target/{debug,release}` 拼接 bin 名；文件不存在则 panic，提示先执行 `cargo build -p nanobuild-mcp --bins --features fixture-server`。不写死机器路径，也不依赖 examples。

- [ ] 测试结束验证 wait 已回收、hang 可 cancel、stderr 不锁死、重复 cursor 失败、schema/总目录超限不发布半份目录、oversized 在解码前失败且内存不随消息无限增长。
- [ ] 单独提交 `feat(mcp): add bounded stdio client and dynamic tools`。

## T4：增加 Streamable HTTP 与隔离的凭据处理

**Files:** 新增 `crates/nanobuild-mcp/src/http.rs`、tests/http_client.rs；修改该 crate Cargo.toml、config.rs、client.rs、Cargo.lock。

**Interfaces:** `McpServerConfig` 的 HTTP 变体含 url、headers、bearer_token_env_var；新增 `resolve_http_config(config: &McpServerConfig, lookup: impl Fn(&str) -> Option<String>) -> Result<ResolvedHttpConfig, McpError>`。ResolvedHttpConfig 私有敏感字段，不 derive Debug；手工实现脱敏 Debug，仅输出传输类型、server 标识和凭据是否配置，不输出 URL query/header/env/token 值；client::connect 分派到 HTTP transport。

- [ ] 先加纯配置测试：

```rust
// tests/http_client.rs：不改宿主环境，lookup 显式注入。
let raw: nanobuild_mcp::McpServerConfig = toml::from_str(
    "url='https://example.test/mcp'\nbearer_token_env_var='DOCS_TOKEN'"
).unwrap();
let resolved = nanobuild_mcp::resolve_http_config(&raw, |key| {
    (key == "DOCS_TOKEN").then(|| "fixture-secret".to_owned())
}).unwrap();
assert!(!format!("{resolved:?}").contains("fixture-secret"));
```

- [ ] 用本地 Tokio TCP HTTP fixture（或 crate dev-dependency 的轻量 HTTP server）实现 initialize、initialized、分页、call，记录所有 headers；分别返回 application/json 和 text/event-stream，增加 401、403、302、超长 SSE frame、断流模式。
- [ ] 运行 `cargo test -p nanobuild-mcp --test http_client`，确认没有 HTTP connect 分支时失败。
- [ ] 启用 rmcp streamable HTTP reqwest feature，使用该 crate 独享 reqwest 0.13 客户端；禁用 redirects；添加 URL 验证、显式 Authorization、connect/startup/tool 超时。与 T3 相同：必须实现 `StreamableHttpClient` 包装（或等价的帧 reader），在 `post_message`/`get_stream` 进入 SDK 解码前限额 8 MiB；不能依赖 SDK 默认 transport，也不能只截断最终 ToolResult。
- [ ] 测试 token 确实到达目标；注入 sampler-secret 环境并断言未发出；302 不跟随、跨 origin 无泄漏；401 AuthRequired 不重试、403 不误报需登录；无 token 的公开服务可连接；8 MiB 限额在 JSON/SSE 两条路径生效。运行 `cargo tree -p nanobuild-sampler` 核对 reqwest 仍为 0.12。
- [ ] 单独提交 `feat(mcp): add isolated Streamable HTTP transport`。

## T5：会话级 MCP runtime、刷新与调用快照

**Files:** 新增 `crates/nanobuild-mcp/src/runtime.rs`、tests/runtime.rs、`crates/nanobuild-shell/src/extensions.rs`、tests/mcp_lifecycle.rs；修改 shell Cargo.toml、lib.rs、host.rs、session/{mod,actor,turn,tool_calls,compact}.rs。

**Interfaces:** `McpRuntime::new(configs: BTreeMap<String,McpServerConfig>, cwd: PathBuf)`；异步 `initialize(&self, cancel: CancellationToken)`、`refresh_dirty(&self)`、`reconnect(&self, server: &str)`、`shutdown(&self)` 均返回 `Result<(),McpError>`；同步 `snapshot(&self) -> McpRuntimeSnapshot`（generation、statuses、registrations）。状态类型为 Spec M4 六种。`ExtensionRuntime` 持有 Arc<McpRuntime>，先只含 MCP；`SessionWiring` 增加可选配置并保留 new 默认空。turn 执行使用 worker 局部快照，禁止写入共享 `TurnCtx`：

```rust
struct TurnExecution {
    tools: nanobuild_tools::ToolSnapshot,
}
// process_conversation_turn(..., exec: TurnExecution)
// 采样循环：exec.tools.definitions()，禁止 ctx.bridge.tool_definitions()
// execute_tool_calls(calls, ctx, cancel, tools: &ToolSnapshot)
// execute_prepared：tools.call(ctx, name, args).await，禁止 ctx.bridge.call
```

- [ ] 测试创建两个 fixture：一个正常，一个 hang；全局启动 deadline 到后正常可调用，hang 为 Failed；测试 ready 服务的 list_changed 只标脏，不改变已持有的 ToolSnapshot。另测：idle 时标脏后发下一条 prompt，必须观察到一次 `refresh_dirty`（或等价 RPC list），新 `TurnExecution` 使用刷新后的 generation；刷新失败则该服务工具被移除且 `replace_mcp_tools` 不被更低 generation 写回。
- [ ] 运行 `cargo test -p nanobuild-shell --test mcp_lifecycle` 前先 `cargo build -p nanobuild-mcp --bins --features fixture-server`，确认未装配 runtime 时失败。
- [ ] 实现 4 并发与 30 秒 deadline；旧 generation 的完成事件必须丢弃并关闭迟到连接。refresh 完成后对 T1 registry 做整批替换（generation 严格递增）；失败服务删旧工具，其余服务保留。无 MCP 配置时 initialize 不 spawn 进程。
- [ ] actor `run()` 在第一次 `recv` 之前：若存在启用的 MCP 配置，以 T0 会话级 `ExtensionOperationKind::Initialize` 启动握手并发布 Connecting，不登记 RunningTurn。然后才处理已排队的 Prompt。断言：handle 返回后、测试在发送任何用户 prompt 之前查询，状态已是 Connecting 或 Ready/Failed；即使立即 `send_prompt`，第一条 turn 也进入 `WaitForExtensions` 而不是在 Initialize 启动前采样。`/mcp` 等价查询不触发连接。Ctrl-C/Shutdown/clear 在无 turn 时也能取消该操作并回收进程。
- [ ] 用户 turn 先登记 RunningTurn。若 dirty 且无 in-flight refresh，worker 启动 `RefreshCatalog`，再 `WaitForExtensions`（等待已在进行的 initialize 或这次 refresh），使用本轮 cancel、lifetime cancel 和有界 deadline；actor 不 await 网络。禁止把首次握手推迟到第一条 prompt，也禁止在 turn 内启动首次握手。准备完成且未取消时把 `ToolSnapshot` 放进 `TurnExecution`，再进入采样，向本 turn 多轮 sampler、`execute_tool_calls` 和 compact 传同一快照。准备被取消不发模型请求，保留已成功初始化的其他连接；旧 epoch/generation 结果不得发布。
- [ ] 增加规范取消控制流，测试计数器断言一次 invoke 只发一次 RPC：

```rust
// client::call 的核心顺序（service call future 由 SDK 创建）：
// tokio::select! {
//   _ = cancel.cancelled() => Err(McpError::Cancelled),
//   result = tokio::time::timeout(tool_timeout, call_future) =>
//       result.map_err(|_| McpError::Timeout)?.map_err(McpError::from),
// }
// 不能把 tools/call 包进 reconnect/retry 循环。
```

- [ ] 验证 cancel 结束本轮但其他客户端仍 Ready；shutdown 生命周期取消优先，进程最多 2 秒后终止回收；registry 持有旧 Arc 不阻止显式 shutdown；clear/resume 先收旧 runtime 再构造新 runtime。断连时 ToolResult 表示结果未知，不能声称远端操作已撤销。
- [ ] 增加三组取消测试：（1）无 prompt、会话级 initialize 挂起时 Cancel；（2）第一条 prompt 赶上未完成 initialize，Preparing 取消，无 sampler 请求；（3）list_changed 刷新挂起时取消。断言 Cancel ack、必要时 TurnEnded、清理完成，下一条排队 prompt 不被错误启动，随后新提交可以恢复工作。
- [ ] 运行 `cargo test -p nanobuild-mcp --test runtime`、`cargo test -p nanobuild-shell --test mcp_lifecycle --test cancel`。
- [ ] 单独提交 `feat(shell): own MCP lifecycle and stable turn snapshots`。

## T6：MCP 配置与用户可见状态

**Files:** 修改 `crates/nanobuild/src/{lib,config,input,main,session_ui}.rs`、Cargo.toml；新增 extensions_ui.rs、tests/mcp_config.rs；修改 shell session/{commands,events,handle,actor}.rs 与 permission_ui.rs 的展示。

**Interfaces:** AppConfig 增加 mcp_servers；FileConfig 中每个服务器先保留为 toml::Value 再单条校验，返回有效配置和 Vec<ConfigDiagnostic>（server、字段、脱敏错误）。新增 SlashCommand::McpList / McpReconnect(String)。SessionHandle 提供缓存快照 `mcp_status() -> Vec<McpServerStatus>` 和立即返回回执的 `submit_mcp_reconnect(server: String) -> SubmittedOperation`；actor 按 T0 异步完成，running turn/已有扩展操作时回复 Busy。新增带 session epoch、operation_id、generation 的扩展状态事件供 UI 更新缓存；禁止查询等待正在进行的网络操作。

- [ ] 写配置有效/无效混合测试；有效 docs 保留，无 command 的 broken 被诊断，不导致全部丢失。复用 Spec TOML 示例做解析 fixture。
- [ ] 添加 parser 测试并先运行 `cargo test -p nanobuild input::tests`：

```rust
assert!(matches!(parse_input("/mcp"), ParsedInput::Slash(SlashCommand::McpList)));
assert!(matches!(parse_input("/mcp reconnect docs"),
    ParsedInput::Slash(SlashCommand::McpReconnect(ref s)) if s == "docs"));
// '/mcp reconnect'、'/mcp unknown'、多余参数 -> InvalidUsage。
```

- [ ] 在 CLI lib.rs 的 run 中将 AppConfig 的 MCP 配置装入 SessionWiring，再传到交互/headless 的新建与 resume；main.rs 仅保留入口调用。为 clear 的会话工厂保留相同 wiring。为 CLI→SessionWiring 所有新建、resume、clear 路径接线，仍只从个人 config 读服务器配置；未知/冲突字段进入对应服务诊断，不静默 serde 忽略。
- [ ] 状态列表使用缓存及状态事件，Connecting 时输入仍可响应取消；在 session_ui 主 select 处理 T0 回执，不在输入分支等待连接完成。MCP 调用卡的完整实现与自动化验收见 T6a；T6 完成不能单独视作 MCP 已交付。
- [ ] 增加非交互测试：Ask 无输入返回错误，无配置时 fixture spawn count=0；配置 secret 在 status/error/Debug/persist 文件均找不到；运行 `cargo test -p nanobuild --test mcp_config` 及现有 `cargo test -p nanobuild --test cli_config`。新会话在发送首条 prompt 前查询状态：有配置时为 Connecting/Ready/Failed 之一，无配置时列表为空且 spawn 为 0。
- [ ] 增加真实 CLI 配置接线测试，覆盖交互/headless × 新建/resume，并单测 clear 工厂；fixture spawn/list 次数证明服务器确实装入 runtime，不能只断言配置解析成功。
- [ ] 更新 README.md/README.zh-CN.md 的 MCP 配置、权限、命令和首期限制；与 T6a 一并验收 MCP 交付。
- [ ] 单独提交 `feat(cli): configure and inspect MCP servers`。

## T6a：MCP 调用卡、权限展示与操作响应

**Files:** 修改 `crates/nanobuild-mcp/src/adapter.rs`、tools/src/presentation.rs、shell/session/tool_calls.rs、CLI permission_ui.rs/session_ui.rs；修改 `crates/nanobuild/src/tui/{transcript,tool_display,render,scrollback,app}.rs` 和 tool_renderers/mod.rs；新增 tool_renderers/mcp.rs；在上述 TUI 模块补充单元测试，在 session_ui_tests.rs 补充交互测试。

**Interfaces:** `ToolProfile::Mcp` 由有效的宿主 McpDisplay 选择；旧记录无 display 使用 Generic，不能按名字包含 `__` 推断可信身份。`McpDisplay` 由 RegisteredTool.origin 和受限参数构造，开始、权限、完成均用同一身份，历史从保存的 display 恢复，不连接服务器。权限决策始终使用 runtime origin，绝不信任历史 display。

- [ ] 先测试 started→finished 摘要刷新：`MCP · docs / search · 执行中` 转为成功/拒绝/取消/超时/失败；不再受 finish_running 仅更新内置工具的白名单限制。状态转换按 call_id 保留焦点和折叠选择。
- [ ] 实现独立 MCP 卡，默认折叠；头部始终显示 server/tool 和状态，展开显示参数、文本/JSON 结果、有界错误和截断提示。result_unknown=true 时说明远端结果未知，不能把本地取消渲染为已撤销；详情保留外部操作不能由 rewind 撤销的说明。只读 hint 不改变分组或权限。
- [ ] 权限卡与准备/运行卡共享 call_id；批准、拒绝和 Ctrl-C 均更新原条目。MCP 卡打断 Read/List/Search 活动组；同名工具不同 call_id、不同服务器不能串结果。卡片使用已有折叠/键盘/鼠标交互，不增加无实现的按键承诺。
- [ ] 统一实时和 restore_tool_display 的大小限制、控制字符清理、未知版本回退；标题/参数/错误不能注入 ANSI/OSC 控制序列。不得把 headers/env/config fingerprint 塞进 display。结果由现有预览上限裁剪并明确提示，不伪称可查看未保存的全部结果。
- [ ] session_ui 的测试用挂起的 reconnect fixture，在连接未完成前注入键盘输入、Ctrl-C、退出，断言被处理；clear/resume 后注入旧 epoch 的状态事件，不改新会话。不得用“接口是 async”替代这一测试。
- [ ] 用同一组事件与持久化 items 比较实时/回放的身份、终态、摘要和正文预览；回放不要求重现临时 spinner 或用户未持久化的折叠选择。覆盖 40/80/120 列、中文长名称、空结果、截断结果、展开后结果更新、复制文本不包含装饰字符、重排后焦点/滚动锚点稳定。
- [ ] 运行 `cargo test -p nanobuild tui::`、`cargo test -p nanobuild session_ui_tests` 和 `cargo test -p nanobuild-shell --test mcp_policy --test tool_lifecycle`；手动 fixture 检查权限→执行→结果。此任务通过后才验收 MCP 交付。
- [ ] 单独提交 `feat(tui): display MCP calls and lifecycle states`。

## T7：独立 Skill 发现、元数据解析和覆盖规则

**Files:** 新增 `crates/nanobuild-skills/Cargo.toml`、src/{lib,config,types,discovery,parse,catalog}.rs、tests/{discovery,parse}.rs；修改根 Cargo.toml/lock。

**Interfaces:** `SkillsConfig` 字段对应 Spec S1；`SkillInfo` 含 name/description/path/base_directory/source/hash/enabled/user_invocable/disable_model_invocation/argument_hint；`SkillDiagnostic` 为 path + kind + message；`SkillCatalog` 保存胜者和诊断。

```rust
// DiscoveryRoots 可显式注入 cwd/git_root/user_dir/home，测试不读真实 HOME。
// discover(roots: &DiscoveryRoots, config: &SkillsConfig)
//     -> Result<SkillCatalog, SkillError>
// parse_skill(path: &Path, text: &str) -> Result<SkillInfo, SkillError>
// SkillError: InvalidMetadata, InvalidName, Io, Limit, NotFound,
//            Disabled, InvocationDenied, Changed, OutsideRoot。
// SkillCatalog::resolve(&self, name: &str) -> Result<&SkillInfo, SkillError>
```

- [ ] 首先添加纯 parse 测试：

```rust
#[test]
fn parses_multiline_frontmatter_and_flags() {
    let parsed = nanobuild_skills::parse_skill(std::path::Path::new("/skills/review/SKILL.md"),
        "---\nname: review\ndescription: |\n  Review code.\n  Check tests.\nuser-invocable: false\n---\nDo review.\n").unwrap();
    assert_eq!(parsed.name, "review");
    assert!(!parsed.user_invocable);
    assert!(parsed.description.contains("Check tests."));
}
```

- [ ] 用 tempfile 建 repo 根/子目录/.nanobuild/.agents/user/extra 同名树；断言近层优先、原生优先、显式 roots 最后、ignore 后回退、disabled 不回退、canonical 去重、同级冲突字典序；运行 `cargo test -p nanobuild-skills --test parse --test discovery` 确认失败。
- [ ] 实现 YAML mapping（不手写 split(':')），解析 BOM/CRLF/多行、无 frontmatter 回退；未知执行字段生成明确诊断。通过受限目录 walk 获得候选，不扫描仓库全部源码；不跟随目录内 symlink。
- [ ] 写深度/entries/文件大小/数量边界、非 UTF-8/坏 YAML/空描述/非法 name、symlink 环/越界、无 Git root 仅 cwd 测试。每个根失败带完整来源，不能拿部分扫描当成功。计算 file hash 用读取到的完整 bounded bytes。
- [ ] 再运行上述测试；`cargo tree -p nanobuild-skills` 应无 tools/shell/mcp/HTTP 依赖。
- [ ] 单独提交 `feat(skills): discover and resolve local skill catalogs`。

## T8：Skill 加载器、模板和 load_skill 工具

**Files:** 新增 skills/src/{load,template}.rs、skills/tests/load.rs、tools/src/implementations/load_skill.rs、tools/tests/load_skill.rs；修改 skills/lib.rs、tools Cargo.toml、lib.rs、implementations/mod.rs、registry.rs，以及 shell/session/tool_calls.rs。

**Interfaces:** `InvocationSource::{User,Model}`；`LoadedSkill { name: String, source: String, base_directory: PathBuf, content: String }`；`load_skill(catalog: &SkillCatalog, name: &str, args: &str, source: InvocationSource) -> Result<LoadedSkill,SkillError>`。`expand_template(body: &str, args: &str, skill_dir: &Path) -> Result<String,SkillError>`；LoadSkillTool 持有会话 catalog 的 Arc 快照，Args={name:String,args:String 默认空}，Output=ToolRunResult，附 T0 SkillDisplay；成功摘要为“Skill · <name> · 已加载”，只表示正文进入上下文，后续任务及工具仍独立执行。

- [ ] 先写模板安全与资格表测试：

```rust
#[test]
fn substituted_arguments_are_not_expanded_again() {
    let text = nanobuild_skills::expand_template(
        "$ARGUMENTS at ${SKILL_DIR}", "${SKILL_DIR}", std::path::Path::new("/skills/review")
    ).unwrap();
    assert_eq!(text, "${SKILL_DIR} at /skills/review");
}
```

- [ ] 运行 `cargo test -p nanobuild-skills --test load` 先确认失败；以 S3 真值表全部五行覆盖 User/Model 两入口。
- [ ] 实现精确 catalog 查找、资格校验、有界读取/hash 校验、单次模板扫描。文件重新打开须拒绝 symlink 逃逸；不能先 canonicalize 检查再无保护跟随被替换的链接。可将现有 tools anchored 打开思路移植为 skills 私有文件读取帮助函数，避免引入 skills→tools 环依赖。
- [ ] T8 在 RegistrationAccess 增加 Skill { catalog: Arc<SkillCatalog> }，与 LoadSkillTool 绑定同一 Arc。新增 `PreparedSkillCall { catalog: Arc<SkillCatalog>, name: String, path: PathBuf, expected_hash: String, args: String, source: InvocationSource }`；prepare_access 从注册元数据解析并校验名称/资格，返回真实路径的 Read 访问与该准备结果。权限通过后 PreparedInvocation::Skill 走 LoadSkillTool::run_prepared(ctx, prepared)，`run_prepared` 异步返回 ToolRunResult，在 blocking worker 中调用共享 `load_prepared(prepared: &PreparedSkillCall) -> Result<LoadedSkill, SkillError>`（放 skills crate，PreparedSkillCall 同样定义于 skills，避免 skills→tools 依赖）；不能从另一个当前 catalog 重新解析名称。独立工具 run 入口也委托同一准备/加载实现。
- [ ] 测试未知/禁用 Skill 产生 PrepareError 且无读文件操作；获取准备结果后替换 registry catalog，旧调用仍核对原 path/hash，新调用使用新版。两个 User/Model 入口共用该准备结构，User 的 source 为 User，避免把用户调用误按 Model 资格过滤。
- [ ] LoadSkillTool 在测试中以 SkillLoader origin 手动注册。生产注册由 T10 的会话装配决定，不在本任务写入 host。预检从已解析 catalog 获取真实 SKILL.md 路径，进入 Read policy；不存在/禁用/资格不符先返回结构化错误。将 `load_skill` 加入 `AUTO_ALLOW_TOOLS`：无规则时默认允许 loader 读该 `SKILL.md`；`evaluate_all` 对 Read 的 Deny 仍先于 bypass，Ask 仍 `forced_ask`。不要给 scripts、父目录或任意路径做 auto-allow；`prepare_access` 只返回这一文件的 `ToolAccess::Read(Some(path))`。不改变一般 `read_file` 的边界。补充测试：无规则时零次 permission.request 且读成功；显式 read Deny 该路径则不读文件；Ask 规则仍请求一次。
- [ ] 在 tools/tests/load_skill.rs 通过 bridge 调用 JSON 参数并断言 prompt_text 包含正文/base_directory、ok=true；未知名称/路径字符串/文件变更/删除/参数超限/展开超限返回 ok=false；恶意 `$(touch ...)` 和 fenced bash 只原样输出，磁盘无新文件。
- [ ] 运行 `cargo test -p nanobuild-skills --test load` 与 `cargo test -p nanobuild-tools --test load_skill`，检查 preview/错误不泄露未授权正文。
- [ ] 单独提交 `feat(skills): load skills through the tool permission path`。

## T9：请求级 Skill 目录、预算与恢复兼容

**Files:** 修改 `crates/nanobuild-chat/src/{commands,actor,handle}.rs`、agent Cargo.toml/src/{prompt,builder}.rs、shell/extensions.rs/session/{turn,compact}.rs；新增 chat/tests/extension_context.rs、agent/tests/skills_prompt.rs、shell/tests/skills_history.rs。

**Interfaces:** 新增 `ChatStateHandle::build_request_with_extension_context(tools: Vec<ToolSpec>, scope: ProviderScope, extension_context: String) -> ChatResult<ChatRequest>`；旧 build_request 委托空 string。SkillCatalog 新增 `model_listing() -> Result<String,SkillError>`。ExtensionRuntime 的本轮快照同时持有 ToolSnapshot 和 SkillCatalog；在 actor 空闲提交 reload 时一并发布。

- [ ] 在 chat 测试用 tempfile 建 ChatStateHandle，连续 build_request 两次；验证请求含 name/description，不含正文，items() 不新增 catalog item，重复构造不增长历史。加入旧 API 空目录输出保持相同的断言。
- [ ] 运行 `cargo test -p nanobuild-chat --test extension_context` 先失败。
- [ ] ChatCommand::BuildRequest 增加 extension_context，在 repair_and_build 产出的 request clone 上附目录到 system，绝不更改磁盘历史。目录固定宿主说明与数据部分分隔；model_listing 过滤 model-disabled 与 disabled，转义名称/描述，超 64 KiB 返回 Limit 并以空目录继续。
- [ ] agent 定义初始 system 仍由现有 renderer 生成；新增纯目录渲染函数可放 prompt.rs，但实际每次由请求级接口附加一次，禁止同时在 AgentBuilder 固定追加导致双份。
- [ ] 普通采样与所有 compact 预算构造路径传同一 extension_context。现有 ledger 的上次模型计数若对应旧目录，应在 generation 改变时失效并回退完整 request 估算，不能漏算新目录 token。测试上一轮 usage 后 reload 更大目录会提高有效输入估计。
- [ ] skills_history 测试：load 后保存、修改磁盘正文、resume，保留的 ToolResult 仍为旧正文；新调用返回 Changed 或 reload 后新版；compact 丢旧正文后可再次 load；rewind 不触发加载；无新 item kind 的旧 JSONL 正常读取；可选 skill_invocation/outcome/display 往返无损，provider 请求不带 UI 元数据。用户 slash 的完整 content 保留，回放展示使用保存快照，不重新读取文件或把正文摊成用户气泡。
- [ ] 运行 `cargo test -p nanobuild-chat --test extension_context --test persist`、`cargo test -p nanobuild-agent --test skills_prompt`、`cargo test -p nanobuild-shell --test skills_history`。
- [ ] 单独提交 `feat(chat): budget request-scoped skill catalogs`。

## T10：Skill 配置、列表、slash 与 reload

**Files:** 修改 CLI `Cargo.toml`、lib.rs/config.rs/input.rs/session_ui.rs/extensions_ui.rs，shell extensions.rs/session/{commands,handle,actor}.rs；新增 `crates/nanobuild/tests/skills_cli.rs`；更新 README.md/README.zh-CN.md。CLI 依赖 `nanobuild-skills`（T7 已加入 workspace）。

**Interfaces:** AppConfig.skills: SkillsConfig；SlashCommand 新增 SkillsList/SkillsReload/SkillInvoke {name,args}。新增立即返回回执的 `SessionHandle::submit_skill(name: String, args: String, original_input: String) -> SubmittedSkill`、`submit_skills_reload() -> SubmittedOperation`；`skills_status() -> Vec<SkillInfo>` 读取缓存。回执类型见 T0，session_ui 不等待 TurnOutcome 才继续处理输入。SessionCommand 的 SkillPrompt 携带 prompt_id/name/args/original_input/respond_to，队列保存未展开请求；实际 turn 开始后由 actor 调用 T8 User 入口并生成 UserItem。

- [ ] 先测试 slash parser，保留参数的原始空格和引号：

```rust
assert!(matches!(parse_input("/skill review a  \"b c\""),
    ParsedInput::Slash(SlashCommand::SkillInvoke { ref name, ref args })
    if name == "review" && args == "a  \"b c\""));
// '/help' 始终为 Help；同名 Skill 由 '/skill help' 调用。
```

- [ ] Unknown slash 需保留完整 tail（修改 Unknown 的 payload 或增加候选变体），再由 session_ui 查用户可调用 catalog；不得仅保留 `/name` 丢 args。测试未知名仍报 unknown，不发 sampler 请求。原始 original_input 原样保存，不能仅根据 name/args 重建别名调用。
- [ ] 运行 `cargo test -p nanobuild --test skills_cli` 先失败；然后接入 config、列表和三类 slash。列表/reload 不创建 UserItem；reload 正常时原子换 catalog，并按下面规则增删 `load_skill` adapter，运行中 Busy。
- [ ] 仅当 `skills.enabled == true` **且** catalog 含至少一条模型可调用 Skill（enabled、非 `disable-model-invocation`）时注册 `load_skill`。空 catalog、仅用户可调用、或 `enabled=false`：工具表保持 8 个内置工具，不列模型短命令。用户 slash 仍可使用已发现的用户可调用 catalog。reload 使模型可调用条目从 0↔N 变化时，必须原子增删该工具。
- [ ] lib.rs 将 SkillsConfig 装入同一 SessionWiring，交互/headless、新建/resume/clear 都保持配置；补充接线测试：无 Skill 目录时 `tool_definitions().len()==8` 且无 `load_skill`；放入一条模型可调用 Skill 后出现该工具；`enabled=false` 时两入口都不注册。
- [ ] 用户 SkillPrompt 经与普通 prompt 相同的队列/取消/编号路径开始；在已登记的 RunningTurn Preparing 阶段完成准备/权限/加载，成功且未取消才 reserve_prompt_index、begin_prompt 并写一次带元数据的 UserItem，然后进入普通采样循环；调整 process_conversation_turn 接受准备好的输入，禁止重复 push 用户消息；通过同一 catalog+Read policy 检查，再 load User 来源，生成含原始 slash 和展开内容的一个 UserItem，同时保存 T0 可选 skill_invocation 快照。UserItem.content 供模型使用，TUI 根据元数据仅显示原始 slash 和可折叠 Skill 详情，不解析正文分隔符。首次提交立即回显原始命令，后续按 prompt_id 更新加载状态，不再追加重复用户行。加载失败不消耗模型请求、不保存未加载正文；显示关联该 prompt_id 的终态通知。排队时文件变更不能先读旧正文后继续执行。
- [ ] 断言模型 load 与 User slash 分别受资格表约束；startup 与 reload 无效 Skill 都展示来源；自动目录存在但 config disabled=true 时不泄漏内容。`/clear` 重建 catalog、`/resume` 读取当前目录但不重写历史正文。
- [ ] 运行 skills_cli、现有 input/session_ui tests；更新双语 README，提供一个最小 review/SKILL.md 示例、权限说明、目录覆盖规则、reload 与暂不支持字段。
- [ ] 单独提交 `feat(cli): invoke and inspect local skills`。

## T10a：Skill 双入口展示与历史回放

**Files:** 修改 `crates/nanobuild/src/tui/{transcript,tool_display,render,scrollback,app}.rs`、tool_renderers/mod.rs，新增 tool_renderers/skill.rs；修改 CLI session_ui.rs/session_ui_tests.rs、shell/session/actor.rs。复用 T0 UserItem.skill_invocation、T8 SkillDisplay，补充 types 和 chat 的往返测试。

**Interfaces:** 模型 load_skill 使用 `ToolProfile::Skill` 和按 call_id 管理的普通 Tool 条目；用户 slash 使用 User 条目的可选 skill_invocation 展示与独立折叠状态，以 prompt_id 关联实时更新。两入口共用 Skill 详情渲染函数，但不伪造 Assistant tool_call/ToolResult。User 卡的 Skill 详情成为可折叠、可选择的交互目标，需要扩展当前只处理 Tool/Thought 的折叠与 hit-test 路径。

- [ ] 先加回归：UserItem.content 含 200 KiB 正文，skill_invocation.original_input 为 `/review src`；首次展示和 replace_items 后只默认展示原始命令及“Skill · review · 已加载”摘要，不显示 200 KiB 正文。展开仅显示最多 16 KiB 的展示快照及截断提示。
- [ ] 实现模型 Skill 卡和用户 Skill 详情，默认折叠，展示名称、来源、base_directory、参数、正文预览。成功统一称“已加载”；加载失败显示错误原因，后续模型失败不能回写为 Skill 加载失败。不得用 Running 状态覆盖整个后续任务，也不将后来 MCP/bash 自动嵌套到 Skill 下。
- [ ] 以挂起的扫描/加载 fixture 验证 reload 和 Skill 提交期间仍消费输入、取消与退出；spawn_blocking 结果返回时检查 cancel/epoch，取消后的结果不得发布目录或追加 UserItem。运行中的 blocking 文件读取不承诺立即停止，但不能阻塞 UI 或向已取消会话提交结果。
- [ ] 用户加载经过 Preparing/可选 AwaitingPermission/终态事件；开始前从同一 catalog 校验资格，成功后才保存含正文的 UserItem。失败仅在当前 UI 保留调用通知，resume 不凭空补造成功 UserItem；此首期失败通知不持久化的限制写入 README。排队取消同样按 prompt_id 关闭状态，不遗留 spinner。
- [ ] Skill 记录打断本地活动组；其后真实 read/list/grep 仍按本地活动组规则形成新组。测试 `read → Skill → read`、`read → MCP → read` 不合并跨界条目；不修改另一个活动组设计文档的范围。
- [ ] 保存后修改/删除 Skill 文件再 resume，显示原来源和预览且无文件访问；rewind 保留的 Skill 不重载、被截断的条目及焦点清除；compact 删除/摘要旧 UserItem 后不依赖旧卡恢复正文。无元数据的旧 UserItem 继续原样显示，不猜测它是否是 Skill。
- [ ] 覆盖 40/80/120 列、中文/引号/多空格参数、长路径、正文控制字符、展开/折叠、鼠标选择复制、窗口 resize 的焦点和锚点、加载中提交下一条 prompt、批准/拒绝/取消不重复回显。原始参数送模型不变，UI 控制字符净化不改存储正文。
- [ ] 运行 `cargo test -p nanobuild tui::`、`cargo test -p nanobuild session_ui_tests`、`cargo test -p nanobuild --test skills_cli`、`cargo test -p nanobuild-shell --test skills_history`、`cargo test -p nanobuild-types --test extension_display`。测试必须比较真实事件处理/回放后的渲染文本与条目数量，不能只检查字段存在。
- [ ] 单独提交 `feat(tui): display skill invocations and replay snapshots`。

## T11：联合回归与交付验证

**Files:** 新增 `crates/nanobuild-shell/tests/extensions_e2e.rs`（后端联合测试）、`crates/nanobuild/src/extensions_e2e_tests.rs`（CLI 内部联合测试），在 CLI lib.rs 以 cfg(test) 声明后者；修改本计划/spec 仅填写实际验证记录，不篡改历史基线；按实现需要更新两个 README 的验证示例。

**Interfaces:** 使用 T3 `nanobuild_mcp_fixture_server`（正常 MCP 会话）与 `nanobuild_mcp_fixture_fault`（分帧/限额异常）、T4 HTTP fixture、T7 tempfile Skills tree、现有 sampler HTTP mock；路径走 `nanobuild_mcp::fixture_server_bin()` / `fixture_fault_bin()`，不引用 examples。测试只打 loopback，不连接真实 MCP 或付费模型。

- [x] A1：无 MCP 配置、无模型可调用 Skill 的临时目录启动，断言 fixture spawn 次数为 0、请求 tools 长度为 8 且不含 `load_skill`、旧会话可 resume。另测放入一条模型可调用 Skill 后出现 `load_skill`。
- [x] 构建 provider × tool 的测试矩阵：ChatCompletions/Responses/Messages，每种分别返回 docs__echo 和 load_skill 两类 assistant tool call；接到工具结果后返回 final text。断言请求 schema 精确、call id/结果配对、raw MCP 名称、正文仅加载后出现、错误 ok=false 编码正确。
- [x] 再增加“Skill 正文要求使用 MCP”的连续流程：第一轮 load_skill，第二轮 docs__echo，第三轮回答；权限 Ask/Deny 不被正文的“允许所有工具”绕过。
- [x] 对 startup 取消、工具取消、重复 cursor、刷新期间旧 generation 完成、compact/reload 预算、resume/clear 清理分别复用此前 fixture 执行；不要用仅检查函数返回 true 的测试代替观察 RPC 次数/子进程回收/持久化结果。
- [x] 运行 `cargo test -p nanobuild-shell --test extensions_e2e`，遇到失败回到所属任务修复，再运行相关针对性测试。
- [x] 最后统一执行：

```bash
cargo build -p nanobuild-mcp --bins --features fixture-server
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p nanobuild-mcp --all-targets --features fixture-server -- -D warnings
cargo test -p nanobuild-mcp --features fixture-server
cargo test --workspace
cargo tree -p nanobuild-sampler
cargo tree -p nanobuild-mcp
git diff --check
```

- [x] 将输出记录为“命令、日期、通过/失败、环境限制”；没有真实 MCP 登录测试就写未验证，不把 mock 覆盖等同于任意服务兼容。
- [x] 在 CLI 内部 extensions_e2e_tests 模块接入真实 TranscriptModel 与 renderer（必要时仅对 CLI crate 暴露 pub(crate) 测试入口），运行 `cargo test -p nanobuild extensions_e2e_tests`。shell/tests/extensions_e2e.rs 只验证协议/权限/事件/历史，不引用 CLI 私有 TUI、不增加 shell→CLI 依赖。fixture 复用通过测试数据和进程路径，不公开整个 TUI。CLI 联合场景为：模型加载 Skill → MCP Ask → 允许/拒绝 → 最终回答，另测用户 slash 入口；比较实时和 JSONL 回放结果。重跑 T6a/T10a 自动化套件，验证所有 A13–A18，而不是仅靠手动目测。
- [ ] 手动用本地 fixture 验证 `/mcp`、reconnect、`/skills`、`/skill review`、`/skills reload`、Ctrl-C、clear、resume 的展示和可操作性；窄终端下检查参数省略和错误可见。退出后确认 fixture 进程已回收。**未手动验证**（无真实 TUI 会话）；对应行为由 `extensions_e2e` / `extensions_e2e_tests` / T6a / T10a 自动覆盖可测部分。
- [x] 逐条勾选 Spec A1–A18，只有全部首期验收满足才将状态改为已实现；提交 `test: verify MCP and skills across providers`。

### T11 验证记录（2026-09-09）

环境：macos / rustc 1.85.0 worktree `mcp-skills`；`CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`；仅 loopback fixture，无真实 MCP 登录、无付费模型。

| 命令 | 结果 |
| --- | --- |
| `cargo build -p nanobuild-mcp --bins --features fixture-server` | 通过 |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `cargo clippy -p nanobuild-mcp --all-targets --features fixture-server -- -D warnings` | 通过 |
| `cargo test -p nanobuild-mcp --features fixture-server` | 通过 |
| `cargo test -p nanobuild --lib tui::` | 通过（537） |
| `cargo test -p nanobuild session_ui_tests` | 通过（53） |
| `cargo test -p nanobuild-shell --test mcp_policy --test tool_lifecycle` | 通过 |
| `cargo test -p nanobuild --test skills_cli` | 通过 |
| `cargo test -p nanobuild-shell --test skills_history` | 通过 |
| `cargo test -p nanobuild-types --test extension_display` | 通过 |
| `cargo test -p nanobuild-shell --test extensions_e2e` | 通过（14） |
| `cargo test -p nanobuild extensions_e2e_tests` | 通过（3） |
| `cargo test --workspace` | 通过 |
| `cargo tree -p nanobuild-sampler` | sampler 仍为 reqwest 0.12.28 |
| `cargo tree -p nanobuild-mcp` | mcp 为 reqwest 0.13.4 + rmcp 3.2.0 |
| `git diff --check` | 通过 |
| 真实 MCP 登录 / OAuth | **未验证** |
| 手动 TUI `/mcp` reconnect、`/skill review`、Ctrl-C、clear、resume、窄终端目测 | **未手动验证** |

## 六项审核问题闭环

| 审核问题 | 修复任务 | 必须观察的结果 |
| --- | --- | --- |
| slash 回放摊开完整正文 | T0、T9、T10、T10a | 实时/回放原始命令相同，正文默认折叠，模型 content 完整 |
| MCP/Skill 展示数据链缺失 | T0、T6a、T8、T10a | 身份、摘要、预览随开始/结束/持久化一致传递 |
| 预检拒绝/取消无结果卡 | T0、T2、T6a | 每 call_id 一条终态，未执行工具 RPC 次数为零 |
| async 接口仍阻塞 UI | T0、T6、T10、T6a | 挂起操作期间输入/取消可处理，旧 epoch 事件无效 |
| 加载与任务完成混淆 | T8、T10a | 已加载只代表正文可用，后续工具独立展示 |
| 缺少 TUI 自动回归 | T6a、T10a、T11 | 生命周期、回放、布局、选择、活动组边界都通过 |

## 当前代码复审修复映射

| 问题 | 修复位置 | 验证要求 |
| --- | --- | --- |
| 完成事件被整批等待延迟 | T0 | 慢 A/快 B、等待后项权限时 B 仍及时结束；历史保持原顺序 |
| 首次初始化/自动刷新不可取消 | T0.3、T5、T10 | 会话级 Initialize 无 turn 也可取消；Preparing 只等待进行中的握手；取消无采样 |
| Initialize 与首条 Prompt 抢邮箱 | T0.3、T5 | `run()` 先标 in-flight 再 recv；立即 send_prompt 仍 WaitForExtensions |
| dirty refresh 无人启动 | T0.3、T5 | idle 只标脏；下一 turn 登记 running 后启动 RefreshCatalog |
| T0.2 改事件后工作区编不过 | T0.2 | 同一提交改完 ToolFinished 字面量和穷尽 match 忽略臂 |
| Ask 路径 Prepared+权限双卡 | T0.4 | 权限预览按 call_id upsert，bash Ask 仍一张卡 |
| stdio 缺 child-process / 8MiB | T3、T4 | `transport-child-process`；SDK 前包装限额 |
| fixture 放 examples 导致 CI 找不到 bin | T3、T5、T11 | `[[bin]]` + `--features fixture-server`；跨包走 `fixture_*_bin()` |
| origin derive Debug 泄漏指纹 | T1、T3 | 手写 Debug；StaleGeneration 拒绝过期目录 |
| adapter 到 shell 缺少终态类型 | T0.1、T0.2、T3、T6a | ToolRunResult.outcome 全链传递，直播 ToolFinished 同时带 ok 与 outcome |
| Skill 预检拿不到 catalog | T1、T2、T8 | 注册 access 绑定 catalog；准备结果冻结路径/hash，错误不降级为空访问 |
| CLI 配置装配入口遗漏 | T6、T10 | lib.rs wiring 覆盖交互/headless、新建/resume/clear |
| TUI 联合测试 crate 放置错误 | T11 | CLI 内部测真实 renderer，shell 只测后端，无反向依赖 |
| 开始任务与 Debug 描述不一致 | T4、自检与交接 | 从 T0.1 执行；手工脱敏 Debug 测试可编译且不含凭据 |
| T0 单任务过大且漏穷尽匹配 | T0.1–T0.4 | 四个提交；`turn_status` 覆盖新事件；后台 bash 泵不随 Finished abort |
| Exclusive 取消 abort MCP | T0.2、T2 | mutating harvest 等待 call 返回；MCP origin 走 Exclusive |
| 无配置多出 load_skill | T8、T10、T11 | 仅当存在模型可调用 Skill 才注册；A1 工具数仍为 8 |
| ToolSnapshot::call 写成同步 | T1、T5 | `async fn call`；turn 用 `TurnExecution.tools` |
| grant 指纹算法缺失 | T3、T2 | `config_fingerprint` 写入 origin；改 env/url 后 grant 失效 |
| list_changed 订阅不在客户端 | T3、T5 | `McpClient::list_changed` 递增；runtime 只标脏；turn 启动 RefreshCatalog |
| 首次握手绑在第一条 prompt | T0.3、T5 | `run()` 先启动 Initialize 再 recv；首条 prompt 前 `/mcp` 可见 Connecting |

## 自检与交接

设计自检将 Spec M1–M5/S1–S5/U1–U4 与 T0.1–T0.4、T1–T11、T6a、T10a 对齐。实施者尤其需要核对四处运行时边界：目录刷新不能改变已发出请求的权限身份；新目录引起的 token 增量不能被旧 usage ledger 掩盖；turn 只使用 worker 局部 `ToolSnapshot`；会话级 initialize 在 mailbox recv 之前启动，dirty refresh 由已登记 turn 启动。

本计划不包含执行授权，也不代表上面的 cargo 检查已经运行。后续实施先运行实现前基线检查，再从 T0.1 开始，按任务保留独立、可审阅的 diff。
