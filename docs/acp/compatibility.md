# ACP SDK / schema 对照

锁定组合（crates.io，不跟随 main）：

| 组件 | 版本 | 来源 |
| --- | --- | --- |
| `agent-client-protocol` | `=3.3.0` | crates.io；VCS `199532c7433f1aec207dd0cada299901a5621ece`。`src/` 与候选 SDK `f5c0eef0972bbda8e75a151aeb088642911b3568` 的 `src/agent-client-protocol/src` 一致 |
| `agent-client-protocol-schema` | `=1.11.0` | crates.io；VCS `4cf3dd858c819fc3ab99ae53f76883ede0345a10`。SDK manifest 精确依赖此版本 |
| 协议仓库基线 | `24f3b07f44f043c617666c20208b093e919648ac` | 官方 schema 文档基线。crate 版本号仍写 1.11.0，但源码晚于已发布 crate |
| Rust | `1.88.0` | 两份 crate 的 `rust-version`。workspace `edition` 保持 2021 |

SDK 包版本不是 ACP 协议版本。`ProtocolFlavor::V1` / `V2` 对应 schema `ProtocolVersion` 1 / 2。

## 启用的 feature

`stdio`、`unstable_protocol_v2`、`unstable_session_fork`、`unstable_llm_providers`、`unstable_mcp_over_acp`、`unstable_subagents`。

不启用笼统 `unstable`。已发布 SDK 另有、本任务未启用的 feature：`unstable_plan_operations`、`unstable_end_turn_token_usage`、`process`、`schemars`。已发布 schema 另有 `unstable_nes`，SDK 3.3.0 不转发该 feature。

## 稳定方法

与协议基线 `schema/v1/meta.json`、`schema/v2/meta.json` 一致（这两份 meta 在 `4cf3dd8..24f3b07` 没有变化）。

| 面 | 方法 |
| --- | --- |
| v1 Agent 请求 | `initialize`、`authenticate`、`logout`、`session/new`、`session/load`、`session/resume`、`session/list`、`session/close`、`session/delete`、`session/set_mode`、`session/set_config_option`、`session/prompt` |
| v1 Agent 通知 | `session/cancel` |
| v1 Client 请求 | `session/request_permission`、`fs/read_text_file`、`fs/write_text_file`、`terminal/create`、`terminal/output`、`terminal/wait_for_exit`、`terminal/kill`、`terminal/release`、`elicitation/create` |
| v1 Client 通知 | `session/update`、`elicitation/complete` |
| v2 Agent | `initialize`、`auth/login`、`auth/logout`、`session/new`、`session/resume`、`session/list`、`session/close`、`session/delete`、`session/set_config_option`、`session/prompt`、`session/cancel` |
| v2 Client | `session/request_permission`、`elicitation/create`；通知 `session/update`、`elicitation/complete`。没有 v1 fs/terminal |
| 两边 | `$/cancel_request` |

## 稳定 session update

v1 稳定 14 种：`user_message_chunk`、`agent_message_chunk`、`agent_thought_chunk`、`tool_call`、`tool_call_update`、`plan`、`available_commands_update`、`current_mode_update`、`config_option_update`、`session_info_update`、`usage_update`、`notice`、`compaction_update`、`compaction_summary_chunk`。

v2 稳定 19 种：`user_message_chunk`、`user_message`、`agent_message_chunk`、`agent_message`、`agent_thought_chunk`、`agent_thought`、`state_update`、`tool_call_content_chunk`、`tool_call_update`、`terminal_update`、`terminal_output_chunk`、`plan_update`、`available_commands_update`、`config_option_update`、`session_info_update`、`usage_update`、`notice`、`compaction_update`、`compaction_summary_chunk`。v2 另有未识别变体 `Other`，不计入这 19 种。

## 纳入的实验类型

| feature | 官方类型 / 方法 | 身份 |
| --- | --- | --- |
| `unstable_session_fork` | `session/fork` | 实验。fork 成功后会话已按请求的 cwd、additionalDirectories、mcpServers 建立，不必再 load/resume |
| `unstable_llm_providers` | `providers/list`、`providers/set`、`providers/disable` | 实验。`set` 替换该 provider 的完整配置 |
| `unstable_mcp_over_acp` | `mcp/message` | 实验。内层 MCP 错误与外层 ACP 错误分开 |
| `unstable_subagents` | `subagent_update`、`session_message`、`session_message_chunk` | 实验。v1 与 v2 都有 |

## 与协议基线的差异

已发布 schema `1.11.0`（`4cf3dd8`）相对基线 `24f3b07` 的线协议差异如下。其余 diff 是 `Eq` / 注释，不改变 JSON。

| 项 | 已发布 1.11.0 / SDK 3.3.0 | 基线 `24f3b07` 的官方定义 |
| --- | --- | --- |
| `unstable_session_system_prompt` | 无此 feature，也无对应类型。SDK 不能转发 | `session/new`、`session/load`、`session/resume`、`session/fork` 可选 `systemPrompt`。省略和 `null` 都表示 Agent 使用自己的默认指令。客户端只有在 Agent 广告对应能力后才能发送：v1 为 `sessionCapabilities.systemPrompt`，v2 为 `session.systemPrompt`。`mode` 必填，`append` 是默认，`override` 还要求 `systemPrompt.mode.override`。`content` 是内容块数组。未知 mode 保留为扩展值，不能执行时必须返回错误，不能静默丢掉 |
| v2 `capabilities.session: {}` | 类型相同。crate 文档写基线方法为 `session/new`、`session/prompt`、`session/cancel`、`session/update` | 官方说明改为：`{}` 表示支持 `session/new`、`session/list`、`session/resume`、`session/close`、`session/prompt`、`session/cancel`、`session/update`。省略或 `null` 仍表示不支持 session 面 |
| v2 `git_patch` | 枚举值仍是 `git_patch` | 路径必须是绝对路径，包括 `rename from` / `rename to` / `copy from` / `copy to`，不能带 Git 默认的 `a/`、`b/` 前缀。`---` / `+++` 里用 `/dev/null` 表示新增或删除的缺失侧。特殊字符按 Git 的引号规则。不要附带 commit 元数据或邮件信封 |
| v2 `state_update` | 线形状不变：`running` / `idle` / `requires_action` | 前台工作可以不由 prompt 开始（例如后台任务结束后的跟进），状态报告相同。`idle` 期间后台活动仍可发其他 `session/update`，那些通知不改变该状态 |

未纳入、因此也不补进依赖的实验面：`nes/*`、`document/did*`、v1 `plan_update` / `plan_removed`、v2 plan 的 file/markdown 与 `plan_removed`、回合结束时的 token usage 字段。v2 稳定 `plan_update` 的 `items` 形状已在 fixture 中覆盖。

v2 不使用 v1 的 `fs/*` 与 `terminal/*`。对真实 `nanobuild --acp` 的检查里，v2 读文件走本机磁盘，`fs/read_text_file` 次数为 0。这不是未保存编辑器缓冲区的证明。mock、SDK 参考客户端和 IDE 的分别记录见 [interop.md](interop.md)。

## 本地投影日志兼容性

新版可读取原有 schema 1 的 `.projection` 日志。在 macOS 上，首次持久化可压缩的 ACP v2 终端快照时，日志会随该条记录原子升级到 schema 2。两个版本的 ACP 客户端回放时都使用还原后的终端数据。其他平台使用同一解码格式，新增记录以普通格式写入。

仅支持 schema 1 的旧版会拒绝读取已升级的日志。需要用旧版读取历史时，请使用升级前保存的会话目录备份。

正常生成的根会话工具调用 ID 与子会话持久 ID 通常不会冲突。如果历史中这两种 ID 完全相同，未启用原生子会话的 ACP v1 客户端调用 `session/load` 时会在发送回放更新前收到错误，避免在同一会话中出现重复的工具调用 ID。遇到此冲突时，请在发起失败的 `session/load` 请求的连接上，对同一根会话调用 `session/close`。收到关闭成功的响应后，用启用了原生子会话的 ACP v1 客户端调用 `session/load`，或用 ACP v2 客户端调用 `session/resume`，并在 v2 请求中传入 `"replayFrom": {"type": "start"}` 以从头回放历史。

## 默认预算

`ServerLimits::default()`：

| 预算 | 值 |
| --- | --- |
| frame | 128 MiB |
| 文本 | 2 MiB |
| metadata / 引用说明 | 4 MiB |
| 块数 | 256 |
| 单图 raw | 32 MiB |
| 附件合计 raw | 64 MiB |
| 图片张数 | 20 |
| 每连接驻留会话 | 16 |
| 并行前台回合 | 4 |
| 出站 | 1024 项且 128 MiB；其中控制 / 终态保留 32 项和 256 KiB，含在总上限内 |
| 每会话权限 / elicitation | 16 |
| 每连接反向 RPC | 64 |
| ACP 内容资源 | 512 MiB |
| 短 RPC / 输出无进展 | 各 30 秒 |
| 清理 | 软期限 5 秒，硬期限 30 秒 |

## 错误码

`ProtocolError` 使用官方整数：解析 `-32700`，无效请求 `-32600`，方法不存在 `-32601`，无效参数 `-32602`，内部错误 `-32603`，请求取消 `-32800`，需认证 `-32000`，资源不存在 `-32002`。

## 收发验证

`SdkWireRig` 使用 `Agent.protocol_router().with_v1(...).with_v2(...)`、typed responder 和内存 `ByteStreams`。Agent 写出的字节只在 `poll_flush` 后才对客户端可见。公共 `ConnectTo` / `Channel` 看不到应用队列、raw transport 队列和 batch 聚合，也不能去掉 payload trace 或 parse-error 里的原始输入。锁定 SDK 因此放在 `vendor/acp-sdk/`，只加中立的 admit / rollback / dispatch / flush 钩子（配额不在 SDK 内）并去掉这些泄露。补丁清单见 `vendor/acp-sdk/PATCHES.md`。v1 prompt 先刷出 `user_message_chunk`、权限请求、`agent_message_chunk`，再刷出带 `stopReason` 的响应。v2 先返回 `messageId`，再按 `user_message`、`running`、权限请求、`agent_message_chunk`、`idle`+`end_turn` 刷出。v2 batch 一次刷出一个 JSON 数组：`session/new` 成功、未知方法 `-32601`、`session/cancel` 通知没有响应。空数组 `[]` 是无效请求 `-32600`。
