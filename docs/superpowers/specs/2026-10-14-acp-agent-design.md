# nanobuild ACP Agent 接入设计

日期：2026-10-14。状态：已完成本轮协议与运行时自审，待用户确认；尚未实现。

## 1. 目标与完整交付范围

用户已确认的目标：让 IDE／编辑器通过 ACP 使用 nanobuild，nanobuild 扮演 Agent；实现必须完整。下面的能力清单是交付合同，实施任务只能拆分施工顺序，不能自行删除功能。

IDE 启动 `nanobuild --acp`，使用标准 ACP 的完整 Agent 接口调用 nanobuild。实现覆盖会话生命周期、配置、内容、工具、权限、客户端交互和清理。现有模型供应商配置、会话 JSONL、权限策略、工具、MCP、技能与子 Agent 继续由运行核心管理；运行核心缺少的接入点也属于本次改造范围。

完整交付同时验证 ACP v1 和显式协商的 v2 draft 路径。v2 的实验状态是协议本身的成熟度，不是将稳定功能延期的理由。协议实现按锁定的官方 schema 判断接口身份，不能按参考仓库所使用的旧 SDK 版本决定当前功能范围。

实现可以拆成依赖有序的施工任务，下面的功能都属于总交付与验收范围，不能完成基础收发后就宣布 ACP 已实现：

| 能力 | 本次交付 |
| --- | --- |
| 协议与传输 | 完整 v1；独立的 v2 draft 协商、路由和状态机；stdio 消息与错误处理 |
| 会话 | 创建、加载并重放、无重放恢复、分页列表、元数据更新、关闭、删除；按官方实验 schema 提供 fork |
| 工作区 | cwd 与 additionalDirectories、多目录授权边界、逐次恢复时的根目录重新绑定及列表展示 |
| 提示与取消 | 文本／思考流、工具和计划更新、使用量、取消；分别实现 v1 完成响应和 v2 接纳／状态观察 |
| 权限 | IDE 确认、四种标准选项、取消及失效处理；记忆操作绑定会话和具体授权范围 |
| 配置 | 模型、供应商路由、推理等级、权限模式、当前值及动态选项更新；v1 旧模式发现与 select／boolean 兼容 |
| 运行反馈 | 上下文压缩生命周期与摘要、临时通知、上下文占用及实际可获取的费用；按版本处理能力门控 |
| MCP | 客户端配置、stdio／HTTP／旧 SSE 兼容、能力协商、连接诊断、生命周期及配置隔离 |
| 命令与技能 | 标准命令目录、参数提示、运行时命令及可调用技能、重载后刷新 |
| 子 Agent | 当前子 Agent 工具与后台行为；协商后的原生子会话、来源关联、历史和权限路由；通用客户端的工具展示 |
| 文件 | v1 客户端文本文件读取／写入、未保存内容、统一的编辑预览／替换／写入记录；客户端无能力时使用本地后端 |
| 终端 | v1 客户端终端创建／输出／等待／终止／释放；前台、后台、超时、cwd／exports 与任务工具 |
| 内容 | 图片、嵌入文本／图片资源、resource link、annotations／metadata、内容顺序、持久化及重放 |
| 用户交互 | 权限与能力协商后的 elicitation；认证及登出对接 nanobuild 实际凭据来源 |
| 可靠性 | 并发、多会话、请求关联、背压、资源预算、断连／进程失败、全路径清理及重连去重 |

能力协商必须准确：客户端没有提供 fs／terminal 等能力时走约定的后端；底层模型不支持某个内容类型时给出明确、可解释的结果。音频能力需与所选模型及 API 的真实输入能力一致，不能声明支持后丢弃，也不能把所有输入一律裁成文本。参考项目的供应商专属登录和私有业务功能按其与 nanobuild 的实际关系映射，不冒充 ACP 标准要求。

v1 的客户端文件方法包含编辑器未保存内容，应纳入实际文件工具路径。[ACP 文件系统说明](https://agentclientprotocol.com/protocol/v1/file-system) v2 draft 已改由客户端提供的 MCP 工具承载文件与命令能力，两个版本必须分开接入。[官方 v2 迁移说明](https://github.com/agentclientprotocol/agent-client-protocol/blob/24f3b07f44f043c617666c20208b093e919648ac/docs/protocol/v2/migration.mdx)

## 2. 已核查的源码与参考方式

本次对照的本地版本：nanobuild `d59b822`、grok-build `f0e3be11`、Codex `44fe510ce3`。开始调查时 nanobuild 工作区干净。

| 项目 | 已确认的边界 | 对 nanobuild 的借鉴 |
| --- | --- | --- |
| nanobuild | `crates/nanobuild/src/lib.rs::run` 负责组装入口；`AgentHost::new_session_with_max_turns` 创建或恢复运行时 | 增加第三种入口，并按 ACP 请求的 cwd 逐会话组装 |
| nanobuild | `SessionHandle` 接收 `SessionCommand`；`subscribe` 的接收端只能领取一次 | 每个会话只建立一个常驻事件转发任务 |
| nanobuild | `SessionCommand::Prompt` 带 `prompt_id` 和最终 `TurnOutcome` 回复；`SessionEvent::TurnEnded` 带同一个 ID | 用回合 ID 关联请求、完成通知和响应，不能只等文本流关闭 |
| nanobuild | `PermissionPreview` 已有 `call_id`、展示数据和 `source_agent_id`；`preflight_one` 把它交给权限处理器 | 复用已有调用关联字段；为拒绝记忆、取消和结构化交互补齐必要的运行时接口 |
| nanobuild | `SessionWiring` 可传入 MCP 配置；`McpServerConfig` 支持 command／url、环境与请求头 | 将 ACP MCP 声明转换为已有配置类型 |
| grok-build | `MvpAgent` 实现 `acp::Agent`，把创建、恢复、提示、取消转交会话运行时 | 参考协议适配与运行核心分离的方式 |
| grok-build | `AcpGatewaySender::session_notification` 不等待客户端确认 | 通知发送与 Agent 执行分离，同时保留有界队列和发送顺序 |
| Codex | app-server 有独立的 thread／turn 请求处理器 | 参考会话路由、请求关联和中断边界 |
| codex-acp | 独立适配器把 ACP 请求转换为 Codex app-server 操作；`AcpAgentRouter.ts` 区分 v1／v2 请求链 | 参考适配器组织方式；nanobuild 直接调用自己的 `SessionHandle` |

关键本地参考文件：

- nanobuild：`crates/nanobuild/src/{cli,lib,headless}.rs`。
- nanobuild：`crates/shell/src/host.rs`、`crates/shell/src/session/{handle,commands,events,tool_calls}.rs`。
- nanobuild：`crates/tools/src/permission.rs`、`crates/mcp/src/config.rs`。
- grok-build：`crates/codegen/xai-grok-shell/src/agent/mvp_agent/{acp_agent,session_setup}.rs`、`crates/codegen/xai-acp-lib/src/gateway.rs`。
- Codex：`codex-rs/app-server/src/request_processors/{thread_processor,turn_processor}.rs`。

线上参考：[codex-acp 的协议路由源码](https://github.com/agentclientprotocol/codex-acp/blob/a636804e57d41c3ec52c40aab9ffcef70de3db5d/src/AcpAgentRouter.ts)，以及其 [ACP／app-server 适配说明](https://github.com/agentclientprotocol/codex-acp/tree/a636804e57d41c3ec52c40aab9ffcef70de3db5d)。

nanobuild 的上述证据路径已检查图谱覆盖及新鲜度。grok-build 和 Codex 的部分图谱路径已过期，关键方法已回到当前源码核对；不据此声称完成了两个参考仓库的全面审计。

## 3. 方案选择

推荐新增独立的 `acp` crate。它负责标准消息、会话路由、事件翻译和客户端交互；模型配置与运行时创建仍由 nanobuild 入口提供。这样可以单独测试协议，也不会让 shell、sampler 或 tools 依赖 IDE 协议。

另两种可选方式：

- 在 CLI crate 内增加 `acp` 模块：改动文件较少，但传输、配置与界面职责更容易混在一起。
- 包装 `nanobuild -p` 子进程：适合文本演示，但现有 stdout／stderr 文本不是结构化协议，权限交互、多会话、工具标识和恢复都需要额外补偿。

建议采用第一种，不增加一套模型循环或工具执行器。

```mermaid
flowchart LR
    IDE[IDE / 编辑器] <-->|ACP v1 / v2 stdio| ACP[acp 适配层]
    CLI[nanobuild 配置与会话工厂] --> ACP
    ACP --> HOST[AgentHost / SessionHandle]
    UI[TUI / headless] --> HOST
    HOST --> ACTOR[现有 SessionActor]
    ACTOR --> MODEL[Sampler / 模型供应商]
    ACTOR --> TOOLS[工具 / MCP / 技能]
    ACTOR --> STORE[ChatState / JSONL]
```

### SDK 与 Rust 版本

依赖选择以完整覆盖锁定的官方协议为准。已核对的官方 Rust SDK 源码版本为 `3.3.0`，其 manifest 精确依赖 `agent-client-protocol-schema = 1.11.0`；源码基线为 `f5c0eef0972bbda8e75a151aeb088642911b3568`。这是候选依赖组合，发布包可获取性和与协议基线逐项匹配情况必须在实施前验证并锁入 Cargo.lock，不能仅凭版本号宣称兼容。

`session/set_config_option` 是主要配置入口，同时提供 v1 旧模式接口的兼容映射。旧 `session/set_model` 不在本次锁定的稳定方法表中，仅作为明确协商的兼容扩展；各入口共用同一份会话状态。

SDK／schema 的版本号与 ACP 的协议版本分别管理。现行稳定 v1 已包含 list、delete、resume、close、config options 和 logout；fork、providers 及原生子会话等按锁定 schema 的实验身份协商。不能把旧参考版本上的 feature 标记沿用为当前标准的分类。

已核对的 SDK workspace 要求 Rust 1.88，而 nanobuild 固定 Rust 1.85。依赖验证和必要的工具链更新纳入实施计划，用完整编译及现有 workspace 检查确定最低可用版本。[锁定的 SDK manifest](https://github.com/agentclientprotocol/rust-sdk/blob/f5c0eef0972bbda8e75a151aeb088642911b3568/Cargo.toml) 对于发布 SDK 尚未覆盖的协议字段或实验 schema，固定精确官方版本并补齐官方类型／扩展路径，不能复制参考适配器已经过期的私有 wire 形状。

SDK feature 按实际接口单独启用：stdio、v2、fork、providers、MCP-over-ACP、subagents，以及确实接入的其他实验功能；不使用笼统的 `unstable` 代替能力审计。依赖验证产物包含版本／feature／schema 对照表、最小 v1／v2 收发与序列化用例、MSRV 编译结果；某个候选组合不匹配时调整依赖或补齐类型，交付能力不随依赖缺口缩减。

## 4. 组件与入口

拟新增 `crates/acp`，主要模块为：

| 模块 | 责任 |
| --- | --- |
| `lib.rs`／`transport.rs` | 公共运行入口、stdio、连接生命周期、有序输出与关闭 |
| `agent.rs` | 实现 SDK Agent 接口，校验初始化与会话请求 |
| `session.rs` | 会话表、同会话提示准入、回合关联、恢复与清理 |
| `session_catalog.rs`／`history.rs` | 列表、resume／load 区别、关闭、删除、fork 及历史／附件重放 |
| `workspace.rs`／`projection.rs` | 工作区身份与根目录集合、持久化消息／工具／计划 ID、跨版本历史投影 |
| `config.rs`／`commands.rs` | 模型／推理等级／模式选项、命令目录、技能和运行时命令 |
| `events.rs` | `SessionEvent` 到 ACP update 的翻译与完成屏障 |
| `permission.rs` | 权限请求及结果转换、会话内授权记忆、模式切换 |
| `content.rs`／`mcp.rs` | 提示内容校验、历史展示、客户端 MCP 配置转换 |
| `client_fs.rs`／`client_terminal.rs` | 客户端文件与终端后端，能力检查、路径身份、状态和资源清理 |
| `v2.rs`／`subagents.rs`／`interaction.rs` | v2 状态机、原生子会话、认证和结构化用户交互 |

`acp` 依赖 SDK 和现有 shell／chat／tools／protocol／mcp／skills；不依赖 nanobuild CLI crate。CLI 提供会话工厂和供应商目录。文件／终端后端抽象定义在与工具运行相邻的现有 crate，由 `SessionWiring`、`TurnCtx` 和 `ToolContext` 注入；现有 sampler、权限与会话核心通过这些接入点复用。

在 `crates/nanobuild/src/cli.rs` 增加 `--acp`。它与 `-p`、位置提示和 `--resume` 互斥；现有供应商参数、`--model`、`--accept-edits`、`--bypass`、`--max-turns` 可作为会话默认值。

`run` 在读取提示、检查 TTY 和创建普通会话之前分流 ACP。初始化不调用模型，也不提前创建持久化会话。使用现有配置优先级：CLI > 环境 > 个人配置 > 默认值；认证方法与 nanobuild 实际凭据来源对应，缺少凭据、认证失败、登出和重新配置均有明确协议结果。登出不误删用户在进程外维护的环境变量或其他供应商配置。

## 5. 协议与运行时契约

### 初始化与能力

分别提供 v1 和 v2 Agent 路由，由初始化的协议版本选择；不把 SDK 包版本当作协议版本。协商完成前拒绝会话流量；不能在一次连接中混用不同版本的消息形状与结束语义。

支持请求的版本时返回该版本；不支持时按官方协商规则返回 Agent 支持的版本，由客户端决定是否继续。v2 仅在明确请求／协商到版本 2 后启用，不能让 v1 客户端自动进入 draft。初始化完成后不允许再次初始化来替换能力、身份或连接版本。v2 使用必需的 `info` 和统一的 `capabilities`，不能发送 v1 的 `clientInfo`／`agentInfo`／两套 capability 包装。

缺省、`null`、`false`、空对象的含义逐字段遵守 schema：v1 fs／terminal 等使用布尔值，v2 支持标记使用对象；v1 compaction、notices 和 boolean config options 必须检查客户端的相应 session 标记。不能把整个 `elicitation: {}` 当成支持 form／url，也不能把任意 `_meta` 内容当成授权。

能力声明来自实际实现和对应版本的官方 schema。load／session capabilities、MCP 各传输、图片／embedded context、配置选项、使用量、子会话与 elicitation 分别验证；可选能力缺失有经过测试的处理路径。实验扩展必须双边协商，不能向普通客户端无条件发送实验消息。

提示内容保持原有块顺序，将文本、图片和资源上下文转换为现有或新增的结构化内容；校验 MIME、编码、URI、尺寸和预算，保留 annotations／metadata 的用途边界。无实际模型支持的类型在提交到 actor 前给出明确错误，不能静默丢弃。[初始化规则](https://agentclientprotocol.com/protocol/v1/initialization)

对外接口清单以官方 meta 为准，每个方法都有独立的成功／失败／取消用例：

| 接口面 | 完整方法 |
| --- | --- |
| v1 Agent 请求 | `initialize`、`authenticate`、`logout`、`session/new`、`session/load`、`session/resume`、`session/list`、`session/close`、`session/delete`、`session/set_mode`、`session/set_config_option`、`session/prompt` |
| v1 Agent 通知 | `session/cancel` |
| v1 Client 请求 | `session/request_permission`、`fs/read_text_file`、`fs/write_text_file`、`terminal/create`、`terminal/output`、`terminal/wait_for_exit`、`terminal/kill`、`terminal/release`、`elicitation/create` |
| v1 Client 通知 | `session/update`、`elicitation/complete` |
| 通用请求取消 | `$/cancel_request`，与 `session/cancel` 的回合取消区分处理 |
| v2 Agent 会话基线 | 声明 `capabilities.session` 后必须提供 `session/new`、`session/resume`、`session/list`、`session/close`、`session/prompt`、`session/cancel` 和 `session/update`；list／resume／close 不再逐个门控 |
| v2 配置与认证 | `initialize`、`session/set_config_option`；声明非空认证方法时提供 `auth/login`／`auth/logout`；delete 由 `session.delete` 门控 |
| v2 Client 请求／通知 | `session/request_permission`、`elicitation/create`；`session/update`、`elicitation/complete`；不包含 v1 fs／terminal 执行回调 |
| 本次实验接入 | `session/fork`、`providers/list`／`set`／`disable`、`mcp/message` 及官方子会话更新；分别采用锁定 schema 的能力与类型 |

[官方 v1 方法表](https://github.com/agentclientprotocol/agent-client-protocol/blob/24f3b07f44f043c617666c20208b093e919648ac/schema/v1/meta.json)，[官方实验方法表](https://github.com/agentclientprotocol/agent-client-protocol/blob/24f3b07f44f043c617666c20208b093e919648ac/schema/v1/meta.unstable.json)。下一编辑建议／文档跟踪属于另外的实验功能面；其身份和 schema 单独列入协议对照，不能把 SDK 暴露这些实验类型解释为所有编码 Agent 必须内置一种新的编辑建议产品。参考项目的 billing、云环境、市场等私有业务同样不属于 ACP Agent 标准方法。

### JSON-RPC、错误与连接状态

连接按未初始化、初始化中、可用、关闭中、已关闭管理。入站请求和出站客户端请求分开关联，完整保留字符串／整数 request ID；反向权限／文件／终端请求不能覆盖同号的入站 prompt。重复活动 ID 不得引起第二次执行，未知或过期回复不得改变会话状态。

stdio 按 UTF-8 换行分帧，JSON 字符串中的换行必须编码转义；同时处理分片读取、多个消息合并读取、CRLF、损坏 UTF-8、超限帧和 EOF。v2 完整支持 JSON-RPC batch：非法条目逐项产生错误，纯通知批次没有响应，空数组无效；批中不能依赖数组位置推断初始化／创建／提示的执行顺序。v1 遵守其单消息传输合同。MCP HTTP／SSE 与 ACP 本身的 stdio 是不同传输层，不把 MCP 连接成功当作 Agent 远程 HTTP 接入已经实现。

错误码保持官方含义：解析错误 `-32700`、无效请求 `-32600`、方法不存在／未协商 `-32601`、无效参数 `-32602`、执行内部错误 `-32603`、请求取消 `-32800`、需认证 `-32000`、资源不存在 `-32002`。非法会话状态／并发 prompt 在副作用前拒绝；状态原因使用可辨识、去除秘密的错误说明。通知永不返回响应。只有 `session/cancel` 确认的回合取消使用标准 cancelled 停止语义，不能把参数错误、资源不足或所有 I/O 错误都包装成取消。

`$/cancel_request` 只关联原请求及它持有的资源，不等同于关闭会话。创建会话在提交前取消须回收临时 actor／MCP／附件；已提交的配置或删除不能因迟到取消而虚构回滚。v2 prompt 插入前可返回请求取消错误；插入后仍返回该消息的 ID，停止运行使用 `session/cancel` 和 idle 状态确认。

v2 的未知 enum／tagged union 按官方前向兼容规则保存和安全处理：存储／重放不丢失未知原始值，无法执行的内容或重放 cursor 给出明确错误，未知权限 outcome 一律不能当成允许。自定义方法和 union 值使用官方扩展命名规则。[锁定的 v2 schema](https://github.com/agentclientprotocol/agent-client-protocol/blob/24f3b07f44f043c617666c20208b093e919648ac/schema/v2/schema.json)

### 模型、推理等级与命令目录

`session/new`／load／resume 返回 `configOptions` 的真实当前值与可选值。模型选择包含供应商路由，使用 `SessionHandle::set_route`；推理等级使用 `set_effort`。选项来自现有模型目录及 thinking map，变更后更新完整选项状态和对应通知，权限模式也使用同一状态源。[配置选项规范](https://agentclientprotocol.com/protocol/v1/session-config-options)

当前 actor 在 route 切换忙碌时返回错误；ACP 接入增加独立的配置提交队列。模型／推理等级请求在运行中也可提交，当前回合保留其模型、推理等级和窗口快照，在回合执行收尾后、发布下一次可准入状态前按顺序提交；RPC 在实际提交后才返回完整当前值，不先把 IDE 切到未生效的模型。等待的配置请求可被 `$/cancel_request` 移除，取消回合／权限回复／close 不等待配置队列锁。提交时重新校验目录与凭据，失败保留原状态；持久化失败不得发布成功通知。收尾顺序是旧回合输出、待提交配置及相关通知、完成响应／v2 idle、下一回合准入；不能先发送“已 ready”的 idle 再以待提交配置为由拒绝下一提示。

权限模式在下一次权限判定边界生效，不自动批准已经发出的确认。模式、CLI 默认值和会话内授权记忆不是同一字段；降低权限必须使后续判断遵守新模式。v1 new／load／resume 同时返回真实 `modes` 与 `configOptions`，旧 `set_mode`、`current_mode_update` 与 mode config option 保持一致；v2 不发送旧模式字段或通知。

select 的选项 ID 和顺序稳定，模型 ID 包含供应商身份，依赖项变化后返回完整选项集合并发送 `config_option_update`。boolean 选项在 v1 仅向声明 `session.configOptions.boolean` 的客户端提供，否则使用等价 select；v2 按其 schema 处理类型判别和 `configId` 字段。每个选项有可用默认值；非法 ID、类型和值不会修改运行态。[锁定的配置选项规范](https://github.com/agentclientprotocol/agent-client-protocol/blob/24f3b07f44f043c617666c20208b093e919648ac/docs/protocol/v1/session-config-options.mdx)

命令目录通过标准 `available_commands_update` 发布；内置运行时命令和 `SkillCatalog` 中可用户调用的技能都进入目录，并在创建／恢复、技能启用变化和重载后刷新。命令有描述及参数提示，使用现有安全解析与 actor 操作，不把 TUI 菜单渲染输出当作协议内容。[命令规范](https://agentclientprotocol.com/protocol/v1/slash-commands)

为现有每个 SlashCommand 建立 ACP 行为对照：直接 actor 操作、协议会话／配置操作、文本结果或客户端显示动作都给出实际执行路径；同名技能与内置命令有确定的解析优先级。涉及 rewind／clear／delete 等历史修改的命令遵守同一生命周期锁与投影失效规则。v2 new／resume 可返回初始 `availableCommands`，之后通过完整目录更新刷新；本地处理的命令输入也必须取得用户 message ID 并回显，不能绕过提示插入合同。

### 图片与资源上下文

图片经过现有 `accept_encoded_image` 校验并进入 `SessionImageStore`，用结构化图片引用／span 保持与文本的次序。配置中的模型图像输入能力与协议输入校验保持一致，模型切换后同步更新相关选项和诊断；附件既参与采样，也能跨进程恢复及历史重放。

embedded resource 与 resource link 保留 URI、标题、MIME、annotations／metadata 和上下文边界；文本和图片使用同一内容预算。text 与 resource link 是两个版本的基础输入能力：不能仅因无法自动解析某个合法 URI 就丢弃或拒绝整条引用；保留引用信息交给模型，需要获取正文时再通过经授权的文件后端或 MCP 资源路径访问。链接不自动授予文件、网络或跨服务器读取权，未知 scheme 不触发猜测式下载。损坏附件、确实不支持的内嵌二进制类型和超预算资源在准入前报错，不用空字符串替代。[内容规范](https://agentclientprotocol.com/protocol/v1/content)

### 工作区与多目录

会话使用显式 WorkspaceIdentity，记录逻辑 cwd、执行后端命名空间、路径映射和有效根目录 `[cwd, ...additionalDirectories]`。默认 stdio 部署使用共享文件系统；远端命名空间只能通过已配置、可验证的后端／MCP 映射接入，不能把 Agent 本机同名目录当作远端目录。现有 `AgentHost` 的本地 canonicalize 和工具路径守卫需按后端身份扩展，不能一边承诺远端路径、一边仍强制所有路径存在于 Agent 本机。

additionalDirectories 的每个条目必须绝对、规范化、去重并保持可报告的顺序；cwd 仍是相对路径基准和历史归属基准。会话创建／load／resume 使用请求完整的根集合，省略或 `[]` 代表不激活附加目录，不从历史隐式恢复。恢复时 cwd 必须匹配，附加根允许按规范变更；目录列表没有改变 cwd 的语义。

同一根集合与身份贯穿读取、预览、写入、grep／list_dir、终端 cwd 校验、MCP 资源和子 Agent 继承；附加根不覆盖硬 Deny、敏感路径或 sandbox 要求。外部 MCP 的权限与沙箱合同另行验证，不能声称仅凭一个根列表就限制了任意 MCP 或任意 shell 的全部行为。列表返回会话当时的 ordered additionalDirectories；它是信息，不是下一次恢复的授权。[多目录合同](https://github.com/agentclientprotocol/agent-client-protocol/blob/24f3b07f44f043c617666c20208b093e919648ac/docs/protocol/v1/session-setup.mdx)

### 新建与恢复

每次 `session/new` 使用请求中的绝对 cwd，共享文件系统通过现有 `AgentHost` canonicalize，其他后端通过 WorkspaceIdentity 校验。模型路由、MCP、技能和权限状态逐会话创建；不能从同一份可变 `SessionWiring` 共享会话状态，也不能把进程启动目录当作所有会话的 cwd。

ACP 会话 ID 对应现有持久化会话 ID。`session/load` 通过会话目录索引解析 ID，在匹配工作区身份的目录内恢复；ID 不当作任意文件路径使用。已有驻留 ID 不能创建第二个 actor。idle 时允许重新绑定请求中的根集合和客户端 MCP 配置，采用先验证／准备、再切换的流程；运行中禁止重放或改变工作区，返回无效状态而不改动原 actor。cwd 不一致报错，MCP 配置变化按恢复合同处理，不一律当成非法参数。

会话有创建中、重放中、idle、running／requires_action、关闭中、已关闭、已删除和故障状态。创建／恢复／fork／close／delete 的状态迁移互斥；锁只保护迁移与准入，不覆盖整段模型运行或反向 RPC。当前 prompt 的租约在完成通知屏障后释放，再准入下一 prompt。close／delete 先使会话不可准入，取消并确认原回合与清理，再移除驻留项；失败保留可诊断状态，不能先从表中删除再遗留运行进程。

同一持久化会话增加跨进程写入租约，避免 TUI、多个 ACP 进程或重复 resume 并发写同一 JSONL。列表可读取一致的已提交前缀；fork 取得一致性屏障并生成独立副本，遇到运行中的不可快照状态等待安全点或明确返回忙碌。清理失败时不释放仍被运行资源使用的租约。

v1 load 在完成历史重放后响应，resume 遵守对应的无重放恢复合同；v2 resume 按其 replay 参数与 message ID 合同工作。重放覆盖用户、助手、思考、工具、计划、附件及已协商子会话，过滤 system prompt、内部 reminder、凭据和纯运行元数据；不重执行历史工具或重新请求历史授权。

列表在会话索引上按最近活动时间和 ID 排序，提供工作区过滤与不透明分页 cursor；第一页固定索引快照，后续分页不因并发 rename／创建导致重复或遗漏，cursor 不能解码成任意可读文件路径。会话标题、活动时间和 additionalDirectories 与索引一致，修改后发送 `session_info_update`；缺省／null 的更新含义遵守各版本 schema。

close 等待该会话后台资源清理并保留历史；delete 清理已驻留和仅存磁盘的会话及 sidecar，先持久化删除意图并禁止准入，完成清理后移出正常索引，失败保留可重试记录且不返回成功。fork 创建独立 ID、历史、附件归属与请求指定的工作区／MCP；不复制权限记忆、后台进程、MCP 连接和正在运行的子执行器，也不自动沿用未在 fork 请求中授权的 additionalDirectories。复制历史与新会话发布分成准备／提交，失败回收未发布的副本。实现相应持久化接入点和跨进程测试，不仅注册方法名。

### 历史投影、稳定 ID 与插入确认

协议消息投影持久化在 chat 管理的带版本记录中，与原有 ConversationItem、附件 sidecar 和删除／fork 生命周期关联。协议元数据不进入模型 prompt；旧 JSONL 可继续读取。首次接入既有 TUI 历史时，为确实存在的可展示项目生成并持久化稳定 ID，不伪造过去未记录的增量、工具输出或摘要。

用户、助手、思考消息、工具、计划、压缩和子会话使用 Agent 分配的稳定身份。工具 wire ID 由逻辑会话、执行器、turn 和底层 call ID 映射，不能只使用供应商 call ID 或只给子 Agent 加前缀：同一供应商可能跨回合复用 call ID。权限、工具更新、终端引用和重放使用同一映射。计划更新沿用同一个 plan ID，内部 generation 只表示版本；新计划才分配新 ID。

fork 对新分支的投影身份建立独立映射并重写内部引用，尤其不能让复制出来的子会话 ID 仍指向源分支的可变执行器。历史子会话只有可证明的历史状态，不能带着源分支的 cancel capability；新分支后续重放保持自身映射稳定。rewind／clear 更新投影的可见前缀和 history epoch，不复用已失效回合的身份承接新事件。

v2 为普通 `SessionCommand::Prompt` 增加独立的“消息已插入”回执；现有最终 TurnOutcome 回执继续保留。只有完整输入校验、附件存储和用户消息／投影身份提交成功后，才发出接纳回执并返回 `messageId`，不能把命令入队或 `PromptStarted` 当作插入成功。写入失败在执行采样前结束，并清理暂存附件；已经插入后即使执行失败，也不能回头返回“未插入”的 RPC 错误。

回放从一致的历史前缀开始，先发送完整状态快照，完成发送屏障后才放行新的前台工作和 live update；已保存项目重用 ID。同一连接恢复后的 generation 与回合租约用于拒绝迟到事件。重连若没有收到原 prompt 响应，其插入结果仍可能不确定，不能以文本相同、历史暂未出现或重新认证成功作为自动重发依据。

### 提示、事件与结束

每个会话只有一个常驻事件消费者。同一会话只准入一个 ACP prompt；并发的第二个 prompt 返回明确的忙碌错误，不隐式进入 TUI 队列，也不 steer 当前回合。不同会话可以并发。

为每次准入生成内部 `prompt_id`，使用 `SessionCommand::Prompt`；不使用服务于子 Agent 接纳流程的 `SubmitSubagentPrompt`。下表为 v1 映射，v2 的差异另表规定：

| nanobuild 信号 | ACP 行为 |
| --- | --- |
| 重放中的用户消息 | `user_message_chunk`，保持原始内容顺序 |
| `TextDelta` | `agent_message_chunk` |
| `ReasoningDelta` | `agent_thought_chunk` |
| `ToolCallPrepared` | `tool_call`，使用稳定调用 ID 和 pending 状态 |
| `ToolStarted` | `tool_call_update`，in_progress |
| `ToolOutputDelta` | 对应工具内容更新，不混入助手回复 |
| `ToolFinished` | 对应工具 completed／failed，附展示内容；拒绝、取消保留说明 |
| `TodosUpdated` | ACP `plan` 更新 |
| `SubagentTranscript` | 带子 Agent 来源的工具内容；不作为根会话助手文本 |
| `Usage`／模型窗口等已支持计量事件 | 标准 usage 更新；按版本及实际数据区分上下文量与累计消耗 |
| 队列、扩展加载等内部事件 | 映射已协商的扩展或必要状态，内部数据不直接透传 |
| 匹配的 `TurnEnded` | 触发该回合的通知发送屏障 |

最终响应必须同时满足：拿到该 prompt 的 `TurnOutcome`、消费匹配的 `TurnEnded`，并按顺序发送此前通知。不能以 `Usage`、`StreamStarted` 或单个工具完成判断回合结束。正常助手文本只通过 update 发送，不在最终响应再复制一遍。

上述屏障适用于正常收尾。actor panic、命令回执／事件通道意外关闭或 supervisor 确认执行器退出时，不能永远等待一个不会到来的 `TurnEnded`：关闭该回合准入，排空可发送的已接收内容，按版本报告执行错误，再由资源所有者清理；不伪造正常完成。会话进入故障态，显式恢复从已提交历史和新 generation 重建，历史中的未完成执行标为中断，不自动重发原 prompt 或重跑工具。

`Completed`／`Empty` 映射 `end_turn`；`Cancelled` 映射 `cancelled`；`MaxTurnsReached` 映射 `max_turn_requests`；`Error` 返回相应错误。`StationarityEnded` 是重复工具调用达到停滞阈值，按执行器停滞错误结束并提供说明，不能映射为模型 `refusal`：refusal 还影响后续会话保留语义。运行核心补充最终停止原因的来源；仅真正因输出 token 上限结束时使用 `max_tokens`，仅供应商实际拒绝时使用 `refusal`，中途截断后已恢复成功的回合仍为正常结束。标准 prompt 不隐式 steer；协商后的 steer 操作单独处理转移归属和回执。保持 v1 的“回合结束后响应”语义。[提示生命周期与停止原因](https://agentclientprotocol.com/protocol/v1/prompt-turn)

v2 prompt 插入成功后返回 `messageId`，同时必须回显该 ID 的用户内容；回合完成由状态观察，不再等待 prompt RPC。分别实现以下 wire 合同，不复用 v1 消息类型或只替换方法名：

| v2 输出／交互 | 契约 |
| --- | --- |
| 用户、助手、思考消息 | 使用 `user_message`／`agent_message`／`agent_thought` upsert 或对应 chunk；每条消息有稳定 `messageId`，整条内容替换，后续同 ID chunk 顺序追加 |
| 工具 | 首次和后续都用 `tool_call_update` upsert，不发送 v1 `tool_call`；内容流用 `tool_call_content_chunk` |
| 计划 | `plan_update` 携带 plan ID 和完整 entries；不发送 v1 无 ID 的 plan |
| 文件变化 | `diff.changes` 指明真实绝对路径和操作，可选 `git_patch` 与变化一致；不发送 v1 oldText／newText 形状 |
| 终端展示 | Agent-owned `terminal_update` 与 base64 字节 `terminal_output_chunk`；snapshot 替换、chunk 追加，UTF-8 跨块不损坏；工具通过 terminal ID 引用 |
| 权限 | 必需 `title`，可选 `description` 和 `subject`；工具状态放在 `subject.toolCall`，命令 subject 与执行关联，不用文案覆盖工具标题 |
| 状态 | 使用 `state_update`；真正开始前台工作时 running，等待用户操作时 requires_action，恢复时 running，收尾通知屏障后 idle＋准确 stopReason |

同一消息、工具、终端、计划和压缩的部分更新遵守缺省保留、null 清除、具体值替换的规则；chunk 的 metadata 只属于该 chunk。每个回合可能有多条助手／思考消息，不能把全部增量塞进一个永久 ID，也不能将最终完整快照再当增量追加。v1 文件 diff 必须来自真实 before／after 内容；只有片段时明确展示片段和位置，不能伪装完整文件。

工具拒绝以 failed 状态和明确原因表示；工具取消在 v1 使用其有限状态中的 failed 加取消说明，在 v2 使用标准 cancelled 状态。工具终态与回合停止原因分别关联，不能因为单个工具失败就提前结束仍在运行的回合。

已插入后的失败以 idle 的 `stopReason: error` 和结构化 JSON-RPC error 结束，不能再返回未插入错误或用 `end_turn` 包装失败。多个权限／询问同时挂起时，只有全部阻塞操作解除后才恢复 running；后台任务输出不使 idle 会话变成 running。取消先收尾工具和待发送更新，再发送 idle cancelled。[v2 迁移规范](https://github.com/agentclientprotocol/agent-client-protocol/blob/24f3b07f44f043c617666c20208b093e919648ac/docs/protocol/v2/migration.mdx)

现有队列／steer 能力保留为独立、明确协商的操作，其 lease／安全注入语义由现有 actor 控制；标准 prompt 的单回合准入与这些操作分开。若收到内部 `Steered`，必须按照对应请求归属处理，不能丢失完成回执。

### 压缩、通知、元数据与计量

手动和自动压缩都产生稳定 compaction ID、开始／完成／失败／取消状态与可展示的保留摘要；首次更新固定其时间线位置，摘要快照替换、摘要 chunk 追加，重放沿用 ID。当前 `SessionEvent::CompactionCompleted` 只有耗时与 token 前后数量，接入时补充开始、摘要和终态事件及持久化，不能用一条完成通知冒充完整合同。

v1 仅在客户端声明 `session.compaction` 时发送 `compaction_update`／`compaction_summary_chunk`，否则将必要的状态作为清晰文本说明；v2 按基线 schema 输出。只有安全、可展示的压缩内容进入协议，system prompt、内部 reminder 和供应商隐藏状态不借摘要泄露。[锁定的 v1 schema](https://github.com/agentclientprotocol/agent-client-protocol/blob/24f3b07f44f043c617666c20208b093e919648ac/schema/v1/schema.json)

重试、MCP 诊断、图片省略等必要信息映射 `notice`：v1 检查 `session.notices`，v2 不需要该客户端标记。notice 是临时信息，不进会话历史、不重放，也不依赖用户已看到它才能推进执行。无 notice 能力而必须让用户看到的信息用真实助手消息并纳入历史；notice 不能代替权限请求或最终错误。标题和活动时间通过 `session_info_update` 更新，列表、重放和恢复使用同一份元数据。

`usage_update` 的 `used` 是当前上下文 token 数，`size` 是当前模型窗口，不使用累计账单 token 或把子 Agent 上下文相加。费用仅在供应商提供可验证数量及币种时输出 cost；缺失时省略，不虚构为零。模型切换、压缩和上下文重建后重新发送真实值；原有 token ledger 的累计输入／输出与上下文占用分开。

### 权限与模式

`AcpPermission::request_preview` 使用已有 `PermissionPreview.call_id`、display 和 source_agent_id 构造 `session/request_permission`。子 Agent 的调用 ID 加来源命名空间，其工具更新与权限使用同一标识，避免与父调用冲突。

允许／拒绝一次分别返回现有 `Allow`／`Deny`；具备明确授权键的调用提供会话内 `allow_always`／`reject_always`，增加对应拒绝记忆并确保不误扩展到其他会话或不相关操作。非法 option ID 不能被视为允许；客户端取消映射 `Cancelled`。协议记忆与用户显式要求的配置持久化区分处理。

授权键包含逻辑会话／工作区身份、工具或 MCP 服务器身份及已展示的访问范围，不只包含工具名称。需要细分的路径、命令和写入对象纳入键，选项文案明确“记住”的范围；缺少可证明范围时只提供一次选项。子 Agent 继承规则显式检查，fork／新连接不自动继承未重新授权的记忆。连接、回合、请求和配置 generation 都有效时才接受回复。

既有硬 Deny、敏感路径规则、写入边界仍在 `preflight_one` 判断，ACP 确认和 bypass 不覆盖这些限制。拒绝记忆也在 preflight 判断，不能因为命中旧 allow grant 或自动编辑策略而跳过；显式修改授权范围有独立操作。模式切换复用权限处理器的 bypass／accept-edits 状态，仅影响后续判断，不自动批准已发出的权限请求。[权限消息](https://agentclientprotocol.com/protocol/v1/tool-calls)，[模式接口](https://agentclientprotocol.com/protocol/v1/session-modes)

### MCP

客户端传入的 MCP 声明转换为已有／新增的受控配置，cwd 为该会话工作区；stdio 和 Streamable HTTP 复用现有客户端，v1 的旧 SSE 通过独立兼容传输接入。v2 不存在 SSE 声明，客户端工作区工具和已协商 MCP-over-ACP 使用该版本规定的路径。传输能力声明必须与实际连接测试对应。

个人配置和客户端配置的服务器名称不能重复，冲突返回参数错误；客户端配置只影响当前会话，不写回个人配置或会话 JSONL。参数错误在启动之前返回；连接失败使用现有生命周期诊断，不能宣称连接成功。环境变量和请求头值不输出到日志。[ACP 的 MCP 要求](https://agentclientprotocol.com/protocol/v1/session-setup)

### 客户端文件与终端后端

新增会话级文件后端，并在权限预览、`read_file`、`write_file`、`search_replace`、写入前后记录及历史检查中使用同一份内容来源。客户端有 fs 能力时，读取／替换以未保存缓冲区为准；客户端没有对应能力时选择本地后端，不把有副作用的远端写入错误静默回退成第二次本地写入。

read／write 能力独立协商并测试四种组合。一次编辑的读取、预览、提交和变更记录必须形成一致的后端操作：能力不足时在副作用发生前选择明确的本地操作合同，或说明缺少所需能力；不能混用客户端的 before image 和本地磁盘写入而宣称它们是同一次编辑。

| v1 客户端文本能力 | 后端选择 |
| --- | --- |
| read＋write | 客户端缓冲区为读取、编辑、复查和记录的统一来源 |
| 只有 read | 读取使用客户端；编辑由同一缓冲区的 MCP 补足，或在共享文件系统上采用明确标为“磁盘编辑”的完整本地操作 |
| 只有 write | 同一 MCP 可读来源补足后使用客户端写；否则共享文件系统采用完整本地编辑，不能把磁盘 before 宣称成客户端缓冲区 before |
| 两者都没有 | 共享文件系统使用本地后端；其他命名空间使用已配置的同源 MCP 后端 |

部分能力下的磁盘编辑要在预览／授权中说明内容来源，read、before、commit、after 在该操作内部全部使用本地磁盘；不得声称修改了未保存缓冲区。没有一致来源且不能补足时，副作用前给出能力错误；不调用未声明的方法、不把读失败当作文件不存在。保持已支持命名空间中的工具功能，不用假内容生成 diff。

现有 `ToolContext` 没有通用文件／终端后端；现有 preview 和 `ChangesLedger` 直接读磁盘。这些抽象、注入和读写记录的改造属于完整实现。`SnapshotObserver` 当前是可选槽，生产工具链未完整接入，不能把它写成已经可用的文件回滚机制。原有会话 rewind 语义保持准确，不冒充撤销工作区文件修改。

路径身份与安全校验也进入设计：共享文件系统可复用现有 canonicalize／读授权／写边界；远程路径使用显式工作区映射和可验证路径身份，不用 Agent 本机元数据证明远端路径安全。敏感读、写边界、预览和实际提交使用同一身份；超出可证明边界的操作通过现有拒绝或精确用户授权处理。

标准 v1 fs 只有文本读写，不提供目录、二进制、删除、权限位和原子 CAS。`list_dir`、`grep`、图片读取等既有工具需通过同一工作区的本地／客户端 MCP 补足这些操作，不以缺少标准回调为由删除工具。客户端文本搜索不能依赖不存在的 terminal stdin。编辑器在预览后发生变化时重新读取并校验内容，出现不一致重新预览／确认；未获得原子提交能力时不宣称具备 CAS 保证。

文件读取的 line／limit 按 ACP 一基行号与本地工具 offset 语义转换，覆盖空文件、CRLF、Unicode 和部分行读取。需要编辑的读取必须取得完整文本，不把截断预览作为可替换原文。写请求超时或断连可能已发生副作用，记录“不确定是否提交”并在可验证后端上核对；不自动重发写入或写成成功。MCP 工作区工具采用明确的适配合同／配置绑定，不靠猜测工具名称认定它具备原子编辑或私有文件能力。

终端后端实现 create、output、wait、kill、release，所有成功、失败、取消和超时分支都有资源归属。前台命令通过 wrapper 保留现有 cwd／exports 回传；立即后台及转后台保持现有不回写共享 ShellState 的语义。ACP terminal 无 stdin API，不能靠假设常驻终端 stdin 来保持状态。[终端规范](https://agentclientprotocol.com/protocol/v1/terminals)

后台命令保留当前 `b-*` 任务 ID、`get_task_output` 和 `kill_task` 接口；终端结束后先缓存输出／退出状态，再 release，不能在 Bash 返回后台任务时立即 release 并杀掉它。输出截断、合并 stdout／stderr 与 wrapper 状态协议分别测试，不把终端轮询误当作完整保留本地 Bash 语义。客户端不提供终端能力时继续使用本地 Bash 后端。

前台 shell 状态和完整日志按部署身份选择具体通道：共享文件系统使用现有权限为 0600 的私有状态／日志文件，Agent 直接回收，terminal-only 客户端仍能保留 cwd／exports，不需要虚构 fs capability。远端使用已配置的客户端命名空间私有 helper／MCP 通道，状态以受控记录回收，执行 cwd 在该后端校验；不能把 Agent 本机临时路径或本机 `is_dir()` 检查拿到远端使用。

标准 terminal 回调只有合并文本输出与退出状态，不自行提供私有状态、分离 stdout／stderr 或完整日志补取。纯远端 terminal、无共享路径且无补充通道时，必须明确其标准命令执行语义和缺失状态通道；实现并测试该能力合同，不能承诺不可获得的持久 exports 或私密日志。本次实现包含共享路径和补充通道两种完整状态路径，补充通道的部署配置和联调证据属于验收。任何方式都不把 exports 明文放进模型结果、协议日志或可见终端流。

终端句柄在 create 发出之前登记为待创建，拿到 ID 后转移给唯一资源所有者；取消不能仅丢弃 create future，迟到成功仍须 kill／release。前台、后台和子 Agent 使用同一资源表，恰好一次清理；先缓存终态输出再 release。连接断开已无法发送 RPC 时，记录未确认的远端清理，依赖经验证的客户端连接清理或 helper 租约到期，不虚构 release 成功。TaskRegistry 的进程控制抽象为命令 handle，保留完成结果缓存、最多 64 个完成任务和 active waiter 保护；RPC 等待放在 registry 锁外。

### 子会话、认证与用户交互

根会话、子 Agent 执行器、ACP 子会话 ID 和工具 ID 使用显式映射，权限始终路由到正确的交互会话。协商后的子会话状态、内容和历史采用锁定官方 schema 的消息；普通客户端仍得到清晰的工具展示，不混入根助手回复。fork／load／resume 不能重新执行已经完成的子任务，失败重连也不能自动重发非幂等 prompt。

采用官方 `subagent_update` 及 `session_message`／`session_message_chunk`，先在直接父会话宣布子会话，再发送子流量。每个子会话的可变操作由其自身 capability 授权；不能因为拿到子 ID 就允许独立 prompt、修改配置或关闭它。v1 检查客户端的子会话能力，v2 按其独立实验合同处理。子任务完成不抹去父子关系，重放与再次使用保持 ID 稳定。

完整实现标准认证／登出请求，映射 nanobuild 配置和会话实际凭据生命周期。初始化纯配置解析，不为识别客户端发起模型生成；认证方法有实际处理入口，不用空成功响应掩盖缺失凭据。外部环境／配置凭据与连接登录状态分开；logout 撤销连接登录状态和连接取得的凭据，后续需认证操作返回 AuthRequired。运行中的已授权回合先正常结束，其后停止使用被撤销的凭据；不误删其他供应商或用户在进程外维护的配置。

agent 认证方法走 v1 authenticate／v2 auth/login；terminal 认证方法只有在客户端声明独立的 auth.terminal 能力、且已实现实际登录入口时发布。它由 IDE 另开交互进程，不通过 terminal/create 执行，也不能把该 method ID 交给 authenticate。认证获得的秘密不作为 ACP 内容、模型上下文或 URL 参数回传。[认证规范](https://github.com/agentclientprotocol/agent-client-protocol/blob/24f3b07f44f043c617666c20208b093e919648ac/docs/protocol/v1/authentication.mdx)

实验 providers/list 只输出官方可展示的供应商信息；set 按 schema 替换一个 provider 的完整配置，disable 使后续选择不可用。作用域默认为当前连接及其会话，只有已有明确的持久配置授权才写个人配置。更新重新校验 URL、API 类型与 headers，刷新模型目录并通过配置提交点作用于实际 sampler；禁用当前供应商不静默跨供应商转发提示。headers／token 在恢复、列表和错误中去除秘密。

elicitation 接入运行时的统一询问入口和 MCP elicitation 转发，而不是只提供协议调用函数。form 与 url 分开检查显式能力，校验受限 JSON Schema、accept／decline／cancel 和迟到回复；每次交互绑定连接身份、session／turn 或原 request ID，URL elicitation ID 在未完成请求中唯一，完成只通知原连接。form 和普通聊天不能索取 API key 等秘密；敏感交互必须使用实际安全 URL／登录流程，缺少该能力时明确失败。

无 form 能力的普通问题以助手消息结束当前前台回合，保存待续上下文，由下一次用户提示继续；不能一边占着 prompt 租约等待回复、一边拒绝所有新 prompt。已协商 elicitation 的等待可取消，v2 正确进入／退出 requires_action；没有发生交互时不伪造 completed。[elicitation 规范](https://github.com/agentclientprotocol/agent-client-protocol/blob/24f3b07f44f043c617666c20208b093e919648ac/docs/protocol/v1/elicitation.mdx)

### 取消、断连与资源

`session/cancel` 是通知，不发送 JSON-RPC 响应。它不获取等待整个 prompt 的锁，直接通知当前会话 actor；预览读取、权限等待和前台工具的各阶段都必须能被取消打断，迟到的授权不得恢复已取消的执行。v1 prompt 最终返回 `cancelled`，v2 用 idle cancelled 确认；同一会话随后仍可继续工作。取消导致的底层异常不能盖掉该确认。

取消作用于 actor 接纳通知时的当前回合租约；闲置状态的取消不伪造新回合或修改已经完成的停止原因。回合结束、取消和 close 竞态由同一迁移门控制，必须恰好一个最终响应／idle 终态，且不能把旧回合取消误施加给随后开始的新回合。

标准 cancel 取消对应前台回合及其正在等待的权限／前台工具，并保留已明确转为后台的任务生命周期。子 Agent 和后台任务的定向中断通过相应操作处理，不把关闭整个会话与取消一次提示混为一谈。close／delete／连接关闭必须清理各自拥有的会话、子 Agent、本地／客户端终端、后台进程和 MCP 连接。

stdout 仅用于合法 ACP 消息，诊断写 stderr；协议不能经过 TUI 或 headless 文本渲染器。通知通过单独的有序发送任务转发；权限等待独立运行，不能堵住通知或取消处理。完成响应必须经过相同顺序屏障。[stdio 规范](https://agentclientprotocol.com/protocol/v1/transports)

资源预算按文本、附件、嵌入资源和通知分别计算，输入帧及待发送队列上限必须容纳项目允许的图片大小，不能沿用原文本草案的 4 MiB 帧限制导致合法图片一律失败。会话／任务数量、累计内容和输出缓冲有明确硬上限与错误；慢客户端的背压不能阻塞取消或无界积累内存，也不能静默丢弃正文。

以下为设计默认值，作为可校验配置集中定义，并在实施中做边界测试；不是现有代码已经具备的限制：

| 预算 | 默认值／规则 |
| --- | --- |
| 单条 ACP wire frame | 128 MiB；包含 base64 和 JSON 转义开销，读取时先限长再解析 |
| prompt 文本／内嵌文本 | 合计 2 MiB；内容块不超过 256 个；metadata／引用说明另有 4 MiB 序列化额度 |
| 图片与二进制附件 | 单张沿用当前 32 MiB raw 上限及像素检查，合计 64 MiB raw；图片数不超过现有 sampler 的 20 个 |
| 驻留会话／前台回合 | 每连接 16 个会话、最多 4 个并行回合；同会话最多一个 |
| 出站队列 | 每连接 1024 项且 128 MiB，双重计数；控制与终态保留额度，不绕过正文顺序屏障 |
| 挂起交互 | 每会话最多 16 个权限／elicitation；每连接最多 64 个反向 RPC |
| ACP 内容资源总预算 | 512 MiB，包括正在解码、待发送及投影缓存；分配前预留，失败／取消后归还 |
| 等待和清理 | 文件／终端创建等短 RPC 30 秒默认超时；输出无法前进 30 秒关闭连接；清理有软／硬期限及未确认资源报告 |

输入帧上限验证至少满足 `4/3 × 附件 raw 总量 + 文本最坏 JSON 转义开销 + 元数据额度`；资源超过限制在接纳／副作用之前报错。权限等待不因普通短 RPC 超时自动批准；其结束由用户回复、显式取消或连接关闭控制。

当前运行时事件通道是 unbounded，且工具输出预算不足时可能不发送该增量；只在 ACP writer 外加有界队列无法限制上游内存。完整实现必须贯穿 sampler／SessionEventSender／投影／writer 的预算和取消信号，可合并相邻同 ID 文本但不改次序；无法继续保留输出时明确停止该回合并报告资源错误，不能悄悄丢正文后宣布完成。终端既有截断策略用明确标记和完整日志／可补取内容处理。

断连清理使用已有带确认的 shutdown 路径。适配层自身后台任务必须有取消令牌和 JoinHandle；不能仅丢弃 `SessionHandle`。错误响应不得包含 API key 或 MCP 环境／请求头秘密。

## 6. 实施范围与验收

预期改动：Cargo workspace／lockfile及必要工具链、新增 `crates/acp`、CLI 的 ACP 入口与配置／命令公共部分及实际认证入口、shell 的后端注入和会话／配置生命周期、tools 的统一文件／终端后端、chat 的目录／投影／跨进程租约／fork／附件重放支持、MCP 兼容传输与交互转发，以及中英文使用文档。具体拆分用于施工和审阅，不改变完整交付范围。

协议测试使用内存双工连接与模拟 sampler，验证真实 SDK 消息；stdio 测试启动实际 nanobuild 二进制，检查 stdout 的每一行均可作为 ACP 消息解析。验收至少包含：

1. 初始化在非 TTY 环境工作，不请求模型；未初始化会话请求、CLI 互斥参数、未支持内容得到正确错误。
2. 两个不同 cwd 的会话具有独立历史、路由、权限和 MCP；同会话并发 prompt 被拒绝。
3. 一次带工具调用的完整回合，工具和权限 ID 一致；正文无重复，所有回合通知早于最终响应。
4. 权限允许、拒绝、会话内 grant、非法返回、硬 Deny 与写入边界，包含子 Agent 来源关联。
5. 模型流、执行工具及等待权限时取消；取消后的迟到授权不能执行，后续提示可正常运行。
6. 创建、跨进程恢复、历史重放和再次提示；错误 ID、路径穿越、cwd 不一致不会读取任意历史文件。
7. 客户端 stdio／HTTP MCP 可实际提供工具；名称冲突、配置错误和连接失败可辨识，凭据不进入历史或诊断。
8. 慢客户端、输出错误、EOF 和退出时会话／子 Agent／后台任务／MCP 清理；资源限制确实生效。
9. 现有 TUI、`-p`、`--resume`、供应商、权限和子 Agent 回归保持通过。

补充完整能力验收：

10. v1／v2 每个锁定稳定 Agent 方法的成功、参数错误、无效状态、未知会话和取消路径；v2 接纳、运行、idle、失败、重放和 message ID 合同。
11. 模型／推理等级／模式的目录、切换、失败回滚、运行中提交、能力更新、供应商隔离和恢复；通知与实际采样一致。
12. 图片／嵌入资源／resource link 的顺序、MIME、尺寸、持久化、重放、模型不支持与预算错误；不能静默删除内容。
13. 编辑器未保存内容在读取、预览、替换、写入和变更记录中一致；路径映射、读授权、写边界、远端错误和无能力回退。
14. 客户端终端前台／后台、cwd／exports、超时、输出截断、状态回传、任务工具及所有分支 release，包含没有 fs 能力时的终端状态路径。
15. 命令目录、参数提示、运行时操作、技能调用及重载刷新；权限拒绝记忆和结构化用户询问的取消／失效。
16. 分页列表、close／delete／fork、图片 sidecar 与子会话重放／权限归属；原生能力协商、通用展示和重连不重复执行。
17. 认证／登出／供应商配置与所有已声明 MCP 传输的实际互操作及秘密数据隔离。

本轮自审补充以下必须验收的合同：

18. 初始化版本回退、二次初始化、缺省／null／对象标记、双向同号 request ID、畸形帧和 v2 batch；所有官方错误码及未知类型的安全处理。
19. additionalDirectories 在 new／load／resume／fork 的授权、排序、相对路径、恢复省略即清空、子 Agent 继承和列表展示；共享／远端命名空间不能混用本机校验。
20. v2 用户插入成功与失败的真实回执、live 回显、多消息／工具／计划 ID、upsert 替换与 chunk 追加、null 清除、文件变化和原始字节终端流；跨进程重放 ID 一致。
21. 手动／自动压缩的摘要、开始状态及完成／失败／取消终态、v1 能力门控、v2 基线；notice 不入历史；session_info 与列表一致；上下文占用与费用不混淆。
22. prompt／配置提交／load／close／delete／fork 交错、两个进程恢复同一历史、分页期间 rename／创建、故障删除与 fork 半提交；actor panic／通道提前关闭能结束请求；不存在双 actor、漏清理或重复执行。
23. client fs 四种组合、写入结果不确定、没有原子 CAS 时的内容冲突、共享 terminal-only 与远端 helper 通道、迟到 create、断连未确认 release；预览和权限等待的取消也受预算控制。
24. 普通询问 fallback 结束回合后可继续、form／url 独立协商、秘密不经 form／聊天、MCP elicitation 转发、请求级认证交互及原连接 URL completion；登出后实际停止新凭据使用。

实施时先验证 SDK／schema／工具链，再运行受影响 crate 测试、workspace 测试、fmt 和 clippy。使用官方 SDK 的 `agent-client-protocol-test` 测试设施及锁定 schema 的独立 wire fixtures，不把测试辅助库或只通过反序列化称为完整兼容性认证。

端到端最低覆盖实际 Zed／等价 ACP IDE 的 v1 文本、工具、权限、取消、未保存文件、终端和恢复路径；v2 使用锁定官方 SDK／参考客户端验证整条 stdio 状态生命周期，能提供 draft IDE 客户端时再补实际 IDE 验证。模拟客户端、参考客户端、真实 IDE 三类证据分别记录，不能将某类未跑的检查标成通过。不同客户端的 capability 组合进入兼容矩阵，每项声明能力都有实际运行证据；客户端缺少能力时验证约定 fallback，而不是删除功能。

最终报告按“方法／字段与 capability、运行时路径、测试、联调结果”逐项给出证据和真实外部限制；内部任务分阶段完成不等于缩减最终范围。施工计划为 24 组验收逐项指定负责模块和验证命令，不能只列出宏观功能名。

## 7. 协议版本与功能身份

以官方协议仓库 `24f3b07f44f043c617666c20208b093e919648ac` 和所选 SDK 的 schema 对照为版本基线；候选 SDK 源码为 `f5c0eef0972bbda8e75a151aeb088642911b3568`，Codex ACP 参考版本为 `a636804e57d41c3ec52c40aab9ffcef70de3db5d`。实现前固定一致的依赖组合，并记录任何版本差异。v2 和实验子会话采用官方形状，不复制参考项目过期的 `subagent_spawned`／`_subagent_update` 消息。

“稳定标准”“官方实验扩展”“参考项目私有业务”是不同的协议身份，而不是完成程度。标准能力完整实现并验收；纳入的实验能力独立协商并验收；私有业务按 nanobuild 实际运行能力给出映射和理由。

实施前的技术验证产物必须解决两项具体依赖：SDK／schema／MSRV 的可编译组合，以及远端命名空间 helper／MCP 私有状态通道的实际可用合同。前者靠序列化和编译证据，后者靠真实后端收发和清理证据；不能只写“受控通道”或“使用最新 SDK”便视为已解决。若候选失败，修正技术路线继续覆盖同一交付清单。
