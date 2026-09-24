# nanobuild MCP 与 Skill 功能规格

日期：2026-09-08  
修订：2026-09-09，补齐展示、事件、异步操作与回放契约。同日注明 stdio 为换行分隔 JSON-RPC；锁定会话级 MCP 初始化、以及无模型可调用 Skill 时不注册 `load_skill`。同日再锁定：Initialize mailbox 屏障、dirty refresh 由已登记 turn 启动、origin 指纹脱敏、stdio 8 MiB 包装。2026-09-14，S2 名字改为加载时规范化，见 [2026-09-14-skill-name-normalize-design.md](./2026-09-14-skill-name-normalize-design.md)。2026-09-23，内置工具增加 `todo_write` 后，A1 的计数为 9，见 [2026-09-23-todo-write-design.md](./2026-09-23-todo-write-design.md)。  
修订：2026-09-24，M5 的 image 块改为交给模型，见 [2026-09-24-image-input-design.md](./2026-09-24-image-input-design.md)。音频、非图片 blob 和「不把 base64 塞进 prompt 文本」仍以本文为准。  
状态：首期已实现（2026-09-09 自动化验收）。手动 TUI 与真实 MCP 登录未验证。Skill 名规范化待实现。  
实施计划：[2026-09-08-mcp-skills.md](../plans/2026-09-08-mcp-skills.md)

## 1. 目标与设计选择

MCP 让 nanobuild 调用外部程序或服务提供的工具；Skill 是包含 `SKILL.md` 的目录，用文字说明某类任务如何完成，并可附带脚本、参考资料。Skill 本身不产生额外执行权限；其正文要求调用 MCP 或 bash 时，仍经过同一工具权限链。

目标是参考 Grok Build 的源码边界，在 nanobuild 中实现两个可分别验收的子系统：

1. **MCP 客户端**：配置服务器、连接、发现工具、供模型调用、处理结果、取消与释放资源。
2. **Skill**：发现目录、解析元数据、发布简短目录、由模型或用户按需加载正文、在恢复会话时保持历史一致。

选择“保留现有工具循环，增加独立运行时和适配器”。备选方案如下。

| 方案 | 收益 | 代价 | 结论 |
| --- | --- | --- | --- |
| 独立 MCP/Skills crate，接入现有 ToolBridge | 保留多 provider、权限和持久化链，两个功能可分开交付 | 需要动态注册和访问元数据 | 推荐 |
| 一个通用 `mcp_call(server, tool, arguments)` | 注册简单，模型工具目录较小 | 模型拿不到原生 schema；还需额外搜索/描述工具 | 大规模工具目录阶段再评估 |
| 整体移植 Grok 扩展框架 | 功能接近上游 | 带入 ACP、插件、OAuth、远程管理及 xAI 类型耦合 | 不采用 |

本文所有限制、命令、默认值和分期都是 **nanobuild 的设计决定**；只有第 2 节明确标为源码事实的部分代表 Grok 当前实现。

## 2. 依据与完整对齐清单

### 2.1 源码基线与证据限度

- nanobuild：`1cf0854d21ee61ce037dc70459ef603c852b4d41`，工作区另有 TUI 活动组文档及 CHANGELOG 改动，本提案不修改它们。
- Grok Build：`72a61251fcffb464bcc687aeb5a998e5a98ec0c9`，参考本机 `/Users/wjs/work/ossp/grok-build`。
- 图谱使用 Tier 2，nanobuild generation 为 `2026-09-04T17:13:25Z`，Grok 为 `2026-09-04T16:51:46Z`。已对所依赖路径检查 coverage。多个文件返回 `metadata_changed`，且 Grok 的 `get_tool_registrations` 图谱片段实际落到另一个函数，故关键结论以直接读取的当前源码为准。
- 下表是本次功能范围的对齐清单，不是对 Grok 全仓所有扩展能力的穷尽审计；宽检索已收窄到相关模块，未以宽检索第一页作完整性结论。
- 未运行 Grok MCP/Skill 实例；这是源码推导出的设计，不代表端到端兼容性已验证。

### 2.2 Grok Build 对齐矩阵

以下路径均相对于 Grok Build 根目录；函数名是检索锚点，避免依赖已漂移的图谱行号。

| 能力 | 源码依据与核对结果 | nanobuild 决策 |
| --- | --- | --- |
| 配置与传输 | `crates/codegen/xai-grok-config-types/src/mcp.rs`：`McpServerTransportConfig` 区分 command/args/env/cwd 与 URL/headers；`McpServerConfig` 有 enabled、超时及 OAuth 字段 | 首期支持 stdio、Streamable HTTP、环境变量凭据、enabled、服务器级超时 |
| 依赖隔离 | `crates/codegen/xai-grok-mcp/Cargo.toml` 使用 rmcp 3.2、reqwest 0.13，隔离于其他 crate 使用的 0.12 | 新建 `nanobuild-mcp`；不升级 sampler 的 reqwest |
| 初始化与发现 | `crates/codegen/xai-grok-mcp/src/servers.rs`：`ensure_initialized`、`get_tool_registrations`；初始化后循环 next_cursor 取工具；缺失 schema type/properties 时补 object/空 properties | 首期采用，并增加循环游标和目录总量限制 |
| 动态注册 | 同文件 `McpTool::into_registration`、`McpErasedTool`；限定工具名为 server + `__` + tool，校验歧义及 provider 名称 | 首期采用限定名及身份映射，碰撞不覆盖 |
| 会话集成 | `crates/codegen/xai-grok-shell/src/session/acp_session_impl/mcp.rs`：`ensure_mcp_tools_initialized`、`register_mcp_tool`、`unregister_server_tools`；初始化/注册/移除由会话协调，过滤 disabled/model-invisible 工具 | 首期采用会话所有权、原子替换和工具过滤；不复制 ACP 通信 |
| 状态与资源释放 | `servers.rs`：初始化状态、超时、`SafeTokioChildProcess::graceful_shutdown`、stderr 独立处理 | 首期独立状态、取消、子进程清理；不自动重放失败调用 |
| OAuth、共享客户端、远程扩展 | 同文件存在 OAuth、`SharedMcpPool`、ACP transport 等结构 | 后续范围，首期不宣称兼容需要交互 OAuth 的服务 |
| 目录发现与覆盖 | `crates/codegen/xai-grok-agent/src/prompt/skills.rs`：`list_skills_with_plugins`、`collect_skill_config_dirs`、`dedupe_skills`；本地/祖先/仓库/用户/配置/Server/Bundled/插件多来源 | 首期本地/祖先/仓库/用户/显式路径；采用确定性优先级，简化同级重命名行为 |
| ignore 与 disabled | 同文件：ignore 在合并前过滤；disabled 保留列表项但禁止使用 | 首期采用这一语义；ignore 明确采用路径前缀，不把注释中的 glob 当契约 |
| 元数据 | `crates/codegen/xai-grok-tools/src/implementations/skills/types.rs`：`SkillInfo` 包含 name、description、scope、path、user_invocable、disable_model_invocation、allowed_tools、model 等 | 支持基础字段及两个 invocation 开关；执行权限/model/插件字段明确不生效 |
| 按需加载 | `crates/codegen/xai-grok-tools/src/implementations/opencode/skill/mod.rs`：`SkillTool::run` 查找、读正文、返回内容与目录，未知/歧义返回错误 | 使用 `load_skill` 工具；不把所有正文塞进初始 prompt |
| 参数展开 | `crates/codegen/xai-grok-tools/src/implementations/skills/skill.rs`：`apply_substitutions` 支持 `$ARGUMENTS`、位置参数、SKILL_DIR、SESSION_ID 和 vendor 别名 | 首期只支持 `$ARGUMENTS` 与 `${SKILL_DIR}`；明确不执行命令替换 |
| 用户调用 | `SkillInfo` 有用户调用资格和命令身份；上游有 slash 集成模块 | 首期 `/skills`、`/skill <name> [args]`、`/<name> [args]`；此处是 nanobuild 命令设计，不宣称逐字复刻上游 slash 协议 |
| 高阶生态 | 上游发现代码合并插件、bundled、server sources，元数据支持 paths 条件和 model/effort | 后续增加插件、预装、条件触发、文件监听、独立执行上下文；首期不加载这些语义 |

MCP `tools/list` 分页、`tools/call` 和 `isError` 结果区分可参照 [MCP Tools](https://modelcontextprotocol.io/specification/2024-11-05/server/tools) 与 [2025-06-18 schema](https://github.com/modelcontextprotocol/modelcontextprotocol/blob/main/docs/specification/2025-06-18/schema.mdx)。stdio 传输按 MCP 规范使用换行分隔的 JSON-RPC，消息内部不得含未转义换行；rmcp `3.2.0` 的 `AsyncRwTransport` / `TokioChildProcess` 按行读写，不是 LSP 式 Content-Length。HTTP transport API 以锁定版本的 [rmcp 文档](https://docs.rs/rmcp/3.2.0/rmcp/transport/index.html) 为准；实现时不能从搜索页的 `latest` 推导依赖版本。

### 2.3 nanobuild 现有边界

| 当前代码 | 现状与改造位置 |
| --- | --- |
| `crates/nanobuild-tools/src/tool.rs` | `Tool` 的 id/description 为静态字符串，Args 由 schemars 生成；保留此接口服务内置工具 |
| `crates/nanobuild-tools/src/dispatch.rs` | `ErasedTool::id() -> &str`、`definition() -> ToolSpec`、`call(Value)` 已满足动态工具的基本需要；MCP 直接实现它 |
| `crates/nanobuild-tools/src/bridge.rs` | 目前 register 使用 `&mut self`，定义和调用共享 HashMap；增加受控动态注册与快照 |
| `crates/nanobuild-shell/src/host.rs` | `build_agent_and_bridge` 构造同一个 Arc 交给 Agent 和 TurnCtx；扩展在此装配，继续保持同一实例 |
| `crates/nanobuild-shell/src/session/turn.rs` | 每次采样前从 bridge 取定义并交给 chat.build_request；在这里取本轮稳定工具快照 |
| `crates/nanobuild-shell/src/session/tool_calls.rs` | 统一预检、权限、执行、取消和结果持久化；外部调用必须进入这条链 |
| `crates/nanobuild-tools/src/rules.rs`、`permission.rs` | 现有访问类型为 Bash/Edit/Read，未知名称 accesses_for 返回空；需显式新增 MCP 访问类型，不能靠名字碰巧获得保护 |
| `crates/nanobuild-agent/src/prompt.rs`、`builder.rs` | 已支持 AGENTS.md 与 NANOBUILD_HOME；加入 Skill 目录，保持正文按需读取 |
| `crates/nanobuild-chat/src/handle.rs`、`crates/nanobuild-types/src/conversation.rs` | 已有 System/User/ToolResult/SystemReminder；resume 会应用当前 system prompt，首期沿用现有 history 类型 |
| `crates/nanobuild-shell/src/session/compact.rs` | 预算已包含 tools；目录和加载正文也必须计入预算，不绕过 compact |
| `crates/nanobuild/src/config.rs`、`input.rs`、`session_ui.rs` | 配置目前来自用户 config.toml；slash 为静态匹配；添加配置解析及命令分派 |

## 3. 首期交付边界

**MCP 必须完成**：stdio + Streamable HTTP；initialize/工具分页/调用；稳定限定名；权限；取消、超时、失败隔离；状态查询和手动 reconnect；list_changed 标脏并在下一用户 turn 前刷新；旧工具移除；文本/structuredContent 的有界输出；三种 provider 协议的回归。

**Skill 必须完成**：原生 `.nanobuild/skills` 与通用 `.agents/skills`；用户目录和显式路径；YAML frontmatter；目录覆盖/禁用；元数据 prompt；`load_skill`；slash；恢复/压缩；手动 `/skills reload`。

**后续才做**：MCP server 模式、旧 HTTP+SSE transport、OAuth 登录/refresh、MCP resources/prompts/sampling/elicitation、MCP Apps、多媒体结果原生转发、工具搜索/懒发现、跨会话连接池、配置写入管理命令；Skill 市场/下载/插件包、内置包、vendor 目录自动扫描、文件系统 watcher、条件 paths、位置参数、model/effort 切换、自动运行脚本。

没有扩展配置或目录时，不启动外部进程、不进行 MCP 网络请求、不注入空目录；原有命令和工具行为保持兼容。

## 4. 结构与所有权

```mermaid
flowchart TD
    CLI[nanobuild 配置与输入] --> Host[nanobuild-shell 会话协调]
    Host --> MCP[nanobuild-mcp 客户端与生命周期]
    Host --> Skills[nanobuild-skills 发现与加载]
    Host --> Agent[nanobuild-agent prompt]
    Agent --> Tools[nanobuild-tools ToolBridge]
    MCP --> Tools
    Tools --> Skills
    Host --> Chat[nanobuild-chat 历史与预算]
    Host --> Sampler[nanobuild-sampler 多 provider]
```

- `nanobuild-mcp` 负责 rmcp/HTTP/进程、配置类型、状态、McpToolAdapter；依赖 tools/types，不依赖 shell/agent/sampler。
- `nanobuild-skills` 负责文件发现、解析、覆盖、模板展开；不依赖 tools/shell。`nanobuild-tools` 内的 LoadSkillTool 调用它，agent 仅接收其目录。
- `nanobuild-shell` 持有每个会话自己的 ExtensionRuntime（McpRuntime + SkillCatalog 快照）；新建、恢复、clear、退出均走统一装配/释放路径。
- registry 存储 `Arc<dyn ErasedTool>` 与宿主生成的 origin 信息。`snapshot()` 返回排序的不可变目录；执行批次使用产生该模型响应的同一快照。锁只覆盖 clone/替换，不跨网络 await。
- 目录更新只在两个用户 turn 之间提交。同一 turn 内的多次模型采样使用同一 generation；服务器中途死亡可让调用失败，但不会把旧名称重路由到新连接。
- 客户端运行时绑定独立 lifetime cancel，用户 Ctrl-C 使用 turn cancel；取消一次调用不等于永久销毁其他 MCP 连接。

## 5. MCP 契约

### M1 配置

扩展现有 `~/.nanobuild/config.toml` 的 `[mcp_servers.<name>]`。首期不自动读取仓库 `.mcp.json` 或项目 config 来启动命令；需要项目服务时由用户在个人配置中声明 cwd。此范围与 Skill 的本地目录发现不同。

```toml
[mcp_servers.files]
command = "node"
args = ["/absolute/path/server.js"]
cwd = "/absolute/path/workspace"
enabled = true
startup_timeout_sec = 10
tool_timeout_sec = 60
env = { MODE = "readonly" }
env_vars = ["FILES_TOKEN"]

[mcp_servers.docs]
url = "https://mcp.example.com/mcp"
enabled = true
bearer_token_env_var = "DOCS_TOKEN"
headers = { "X-Tenant" = "example" }
startup_timeout_sec = 10
tool_timeout_sec = 60

[[permission.rules]]
tool = "mcp"
pattern = "docs__search"
action = "allow"
```

- 必须且只能有一个 command 或 url；空值、冲突字段、未知字段、无效头名、非法服务器名、非正超时，报对应服务器 ConfigError 并跳过该条；其他条目继续。TOML 语法错误仍按现有全局配置错误退出。
- enabled 默认 true；timeout 默认 10/60 秒。首期允许 1..=3600 秒；全会话初始化最多 30 秒、并发最多 4。超出总截止时间的服务标为 Failed，可 reconnect。
- command 按可执行文件名解析，args 原样传递，不拼接 shell。cwd 默认会话初始 cwd；显式相对 cwd 相对于 config 文件所在目录解析。禁止空参数环境变量引用。
- env 是显式值；env_vars 是从宿主取值的变量名。默认只继承 PATH、HOME、USER、TMPDIR、LANG、LC_ALL（Windows 扩展时补 SystemRoot/TEMP/PATHEXT）。env 显式覆盖继承值，env_vars 缺失是该服务配置错误。绝不自动继承模型 API key。
- HTTP 仅 http/https；默认要求 https，loopback 可 http。禁止 URL userinfo。禁止跟随重定向；不复用 sampler headers、cookies、API key 或 query 配置。HTTP 401 为 AuthRequired；403 为访问拒绝；首期提示配置 token，不打开浏览器。
- URL query、headers、env 值不得进入诊断、prompt、Debug 和会话日志；状态只显示脱敏 host/path、配置来源、server id。

### M2 名称、schema 与目录

限定名格式为 `<server>__<tool>`。两个分段均只允许 ASCII `[A-Za-z0-9_-]+`、不含 `__`，合计最多 64 字符。违规服务器在配置阶段失败；违规工具跳过并显示诊断。首期拒绝非法名，不做不可逆清洗或截断。原始 tool name 保存在 adapter 中，RPC 不发送限定名。

`ToolOrigin::Mcp { server, tool, config_fingerprint }` 持有 grant 指纹，但权限身份仍是 `(server, tool)`；碰撞检测、规则 pattern 和 UI 身份都不使用指纹。不从模型参数、标题或 split 后的字符串重新推断身份。指纹只在内存里匹配 grant，手写 Debug/Display 省略它，禁止写入日志和 JSONL。内置工具、load_skill 和其他服务器重名时注册失败，绝不覆盖。完全相同原始工具名的重复分页条目视为该次目录刷新失败。目录替换的 generation 必须严格递增；过期 generation 不得写回 registry。

使用 rmcp 执行 initialize 并协商协议，不自行实现 JSON-RPC。`tools/list` 必须取到 nextCursor 结束；重复游标、超过 100 页、单服务器超过 256 个工具、所有服务总计超过 512 个工具、总 schema/description 超过 512 KiB，都产生 CatalogLimit 诊断，不能静默发布部分目录。完整候选目录在通过校验后原子替换。总量选择按 server id 排序，整台服务器接纳或拒绝，保持结果确定。

保留原始 JSON Schema（包括 required、enum、$defs），仅在顶层缺失时补 `type: object` 和 `properties: {}`；显式非 object 拒绝。每个 schema+description 最多 64 KiB。MCP App-only visibility 工具不暴露给模型，未知元数据不转成宿主指令。工具定义排序后交给已有三种 provider 编码器。

### M3 权限与并发

新增 `ToolAccess::Mcp { server, tool }`、`RuleTool::Mcp`，pattern 匹配完整限定名。`Any` 规则同时覆盖 MCP；显式 Deny 始终先于 bypass；Ask 由现有 bypass 规则处理。默认 MCP 为 Ask，`accept-edits` 不自动允许，`readOnlyHint`/`destructiveHint` 只作显示信息。

交互授权允许一次调用，或“本会话始终允许这一工具”；grant 含 server、raw tool、server 配置指纹。指纹基于规范化配置和实际解析出的环境值计算，仅在内存中用于匹配，不展示或写入日志。更新 command/args/cwd/env 引用及其值/URL/headers 后 grant 失效；不在磁盘保存凭据或授权。首期不提供整台服务器的交互永久授权，可用明确配置规则表达通配范围。

非交互模式不等待 stdin；未满足 allow/bypass 的 Ask 返回失败 ToolResult。MCP 名称为 `read_file` 等同名原始工具时也不得走内置 auto-allow。权限 UI 展示真实 server/tool 和有界参数摘要，错误格式与工具结果保持一致。

MCP 调用默认进入现有全局 Exclusive mutation gate，避免与本地写工具并发；不凭服务端只读注解解除。远端服务和 stdio 子进程不受 nanobuild 文件路径 guard 的执行级约束，MCP 授权也不提供远端副作用的 rewind。TUI 在该调用详情说明“外部操作无法由 /rewind 撤销”。

### M4 状态、取消、刷新

状态为 Disabled / Connecting / Ready / Failed / AuthRequired / Stopped。MCP 初始化是会话级受监督操作：不占用 RunningTurn；有界等待期间 TUI 能渲染，且无 turn 时也可取消。actor 进入 mailbox 循环之前，若存在至少一台启用的 MCP 服务器，必须先把 Initialize 标为 in-flight 并发布 Connecting，再 `recv` Prompt/SkillPrompt。禁止把首次握手推迟到第一条用户消息，也禁止在 turn 内启动首次握手。`/mcp` 在首条 prompt 前只读缓存（可为 Connecting）。单服务失败只减少该服务工具。

- `/mcp`：列出状态、工具数量、最近一次脱敏错误；查询不触发连接。
- `/mcp reconnect <server>`：空闲时关闭旧连接、清旧目录、重新连接；运行中返回 Busy，不暗中中断 turn。
- 收到 tools/list_changed：只标脏，闲时不启动刷新。下一用户 turn 在已登记 RunningTurn 之后：若 dirty 且当前没有 in-flight refresh，由该 turn 的受监督 worker 启动刷新（`RefreshCatalog`），再用本轮 cancel 等待；这不是首次握手。刷新失败移除该服务可调用目录，状态 Failed，旧 generation 不得写回 registry。
- 断连不自动重放 `tools/call`；错误可能意味着远端已执行，显示结果未知。新的用户调用或 reconnect 才会发起新的操作。
- 调用超时与 cancel 使用 select；尽可能通过 SDK 取消请求，本地必须结束等待。关闭服务时关闭 stdin/transport，等待最多 2 秒，再终止并 wait 回收；Unix 终止所创建的进程组。stderr 独立排水，最多保留 16 KiB 诊断尾部并脱敏，不能污染 stdout 协议。
- `/clear`、resume 切换、退出均取消旧 lifetime 并 await shutdown；Drop 只作回收兜底，不代替正常 shutdown。禁止模型响应返回后重复写入 tool_result。

### M5 输出

按原始顺序拼接 text blocks；structuredContent 序列化为紧凑 JSON 附在文本后，避免与同内容 JSON text 重复。`isError=true` 对应 `ToolRunResult.ok=false`；协议错误/超时/取消也为 false，并使用不同摘要。

image/audio/blob 不塞 base64；返回块类型与 MIME 的省略说明。resource_link 只作为返回数据，不自动下载；embedded text resource 可作为文本输出。server instructions 不进入高优先级 system prompt。所有外部内容都是工具数据。

prompt_text 最多 256 KiB（含截断说明），按 UTF-8 边界截断；diagnostic/summary 最多 1 KiB。首期不自动保存完整远端输出。传输解码前另设单 JSON-RPC 消息 8 MiB 上限，防止先分配无限内存再截断。rmcp `AsyncRwTransport` 的 `read_until` 与默认 HTTP 帧读取都没有该上限；stdio 与 HTTP 都必须在交给 SDK 分帧/解码之前自行包装限额（超长一行、无换行直到 EOF、超长 JSON/SSE 帧都算超限），不能只截断最终 ToolResult。

## 6. Skill 契约

### S1 配置与发现

```toml
[skills]
enabled = true
paths = ["~/team-skills", "/absolute/path/special/SKILL.md"]
ignore = ["/absolute/path/team-skills/legacy"]
disabled = ["deploy"]
```

默认 enabled=true。自动来源从会话初始 cwd 沿祖先到 Git worktree root（含 root）；没有 Git root 时只扫描 cwd。每层先 `.nanobuild/skills`，再 `.agents/skills`。其后依次为 `NANOBUILD_HOME/skills`（未设时 `~/.nanobuild/skills`）、`~/.agents/skills`、paths 按配置顺序。较近层覆盖较远层，同层原生目录优先。显式路径相对 config 文件目录，`~/` 展开用户 home。

支持 root/SKILL.md 和递归子目录/SKILL.md；每个根最多深度 8、10,000 个目录项，单文件 256 KiB，最终最多 256 个 Skill；达到限制报告错误和来源，不静默丢条目。读取/遍历放 spawn_blocking，不阻塞 async runtime。目录内不跟随符号链接；显式根本身先 canonicalize，以该位置为信任边界。

canonical path 去重 → ignore 规范路径前缀过滤 → 按来源优先级和相对路径排序 → 同名首个获胜 → disabled 标记。相同优先级同名按路径字典序选定并给诊断，不实现上游的重命名救回。ignore 可让低优先级同名回退；disabled 不回退，胜者保持禁用。列表显示胜者来源及被覆盖诊断。

### S2 文件格式

```markdown
---
name: review
description: 根据当前 diff 审核代码问题。
user-invocable: true
disable-model-invocation: false
---
先阅读 ${SKILL_DIR}/references/checklist.md。
审核范围：$ARGUMENTS
```

name 先按 Grok `normalize_skill_name` 规范化（trim、ASCII 小写、非 `[a-z0-9]` 变 `-`、折叠连续 `-`、去掉首尾 `-`），再要求 1..64 个 `[a-z0-9-]` 且首尾不是 `-`。frontmatter `name` 缺失、空、或规范化后非法时用父目录名（同样规范化）；两边都非法才 `InvalidName`。slash、`load_skill`、`[skills].disabled` 查名时对查询串做同一规范化。细节见 [2026-09-14-skill-name-normalize-design.md](./2026-09-14-skill-name-normalize-design.md)。description 缺失时取正文第一个非标题段落，最多 512 个 Unicode 字符；空正文/空描述报无效。frontmatter 必须是 YAML mapping，支持多行 description、LF/CRLF、UTF-8 BOM。语法错误不能回退为正文；无 frontmatter 的普通 Markdown 可使用路径名和首段回退。

识别 `name`、`description`、`user-invocable`、`disable-model-invocation`、`argument-hint`。两个布尔值默认 true/false。未知展示型字段保留在诊断中；`allowed-tools`、`model`、`effort`、`context`、`agent`、`hooks`、`paths` 出现时明确警告“首期未应用”，绝不能默默赋权、换模型或执行。这些标记不改变普通正文加载。

### S3 调用资格与加载

| enabled | user-invocable | disable-model-invocation | 用户 slash | 模型 load_skill |
| --- | --- | --- | --- | --- |
| false | 任意 | 任意 | 拒绝 | 拒绝 |
| true | true | false | 允许 | 允许 |
| true | false | false | 拒绝 | 允许 |
| true | true | true | 允许 | 拒绝 |
| true | false | true | 拒绝 | 拒绝 |

这张表是 nanobuild 的明确语义，不复制上游不同工具实现间可能存在的资格过滤差异。

`load_skill` 参数为 `{ "name": "review", "args": "HEAD~1..HEAD" }`，name 必填、args 默认空。不接受任意文件路径，只从已发布 catalog 解析（查询名先规范化再精确匹配规范键）。关闭 skills、catalog 为空、或没有任何模型可调用条目时，都不注册该工具；用户 slash 仍可使用已发现的用户可调用 Skill。仅当 catalog 含至少一条模型可调用条目时才把 `load_skill` 加入工具表。

启动 prompt 仅含模型可调用条目的 name、description、来源及“使用 load_skill 加载正文”的说明；不含正文，目录上限 64 KiB，超限时整个 Skill 目录禁用并报告，不静默只露前 N 项。用户命令仍可使用已发现 catalog。目录拼接时转义标记字符。

加载的 User/Model 两入口都先解析 catalog 中的真实文件路径并应用 Read policy；显式 Deny 始终有效。已发现的 Skill 根仅给予 loader 读取其 SKILL.md 的默认许可，不扩大普通 read_file 或 bash 权限。加载时重新检查文件在已授权根下，使用有界读取并核对文件 hash；文件与 catalog 不同返回 SkillChanged，要求 `/skills reload`，不把旧元数据配上新正文。对 SKILL.md 及其父目录防符号链接逃逸；读取行为不赋予脚本执行权。有效结果包含 name、source、base_directory、正文，作为普通 ToolResult 持久化。

`$ARGUMENTS` 原样文本替换，`${SKILL_DIR}` 替换 canonical 父目录；一次扫描，不递归展开参数插入的新占位符；没有 ARGUMENTS token 且 args 非空时追加 `ARGUMENTS: ...`。args 最大 8 KiB。位置参数/vendor/plugin token 保持原文并给诊断；命令替换和内联 shell 永远当文本。展开后的内容上限 256 KiB，超限报错，不能截断任务指令假装加载成功。

参考文件与 scripts 仅提示相对于 base_directory 解析；不递归预读、不自动运行。后续 read_file/bash/MCP 调用继续走原有权限。

### S4 slash 与刷新

- `/skills`：列出 name、简短描述、来源、enabled、用户/模型资格、诊断；不向模型追加一次聊天 turn。
- `/skills reload`：空闲时重新扫描、校验并发布完整 catalog；运行中返回 Busy。
- `/skill <name> [args]`：显式入口，支持与内置命令同名的 Skill。
- `/<name> [args]`：内置命令匹配后才尝试 Skill；未知 slash 仍显示未知命令，不作为普通 prompt 发送。
- 内置 `/help`、`/clear`、`/compact`、`/resume`、`/rewind` 等优先级不变；名字为 help 的 Skill 只能 `/skill help`。
- slash 保留 name 后的原始参数文本，不使用重新 join 的 tokens 破坏引号/空格。用户 slash 经会话 actor 排队，在真正开始 turn 时按 User 资格加载，生成一个包含原始调用、来源和展开正文的 UserItem，并以可选 skill_invocation 元数据保存原始命令与有界展示快照；TUI 默认只展示原始命令和加载摘要，正文详情默认折叠，具体见 U1；不能伪造没有 assistant tool_call 的 ToolResult。

### S5 历史、compact 与预算

不新增必须认识的会话 item kind：模型加载保存在 ToolResult，slash 加载保存在 UserItem，目录由当前运行时生成。在 build_request 时以**请求级目录块**附到当前 system 内容，而非反复 push 到历史；新增 `build_request_with_extension_context` 保留旧 build_request API 作为空上下文包装。目录属于受限低信任元数据，固定宿主说明与转义边界隔开，不能让 metadata 提升权限。

普通采样、自动/手动 compact 预算使用同一目录快照。compact 可以摘要掉旧 Skill 正文；之后模型需要细节时重新 load_skill，不维护“曾加载就永不再读”的集合。只要保留的历史仍包含正文，resume 不重新读取本地文件来改写它。新调用使用当前 catalog/hash，历史来源不代表当前启用或授权。

clear 清历史并重建扩展；resume 重新发现与连接；rewind 沿现有历史截断流程，不自动执行/撤销 Skill 或远端工具。没有持久化连接、secrets、运行时 grants。旧会话无扩展字段时可正常加载。

## 7. TUI、事件与历史展示契约

### U1 两种 Skill 入口与 MCP 调用

| 入口 | 默认展示 | 展开详情 | 身份 |
| --- | --- | --- | --- |
| 模型 load_skill | `Skill {name}`（失败才带终态词） | SKILL.md 文件视图：行号 + 语法高亮，含 YAML | 模型 call_id |
| 用户 `/skills <name>` 或 `/<name>` | 独立 User 行（原始命令）+ 独立 Skill 工具卡 | 同上；TUI 拆成两条，历史仍是一条 UserItem | TUI Tool `skill:{prompt_id}`，不伪造 ToolResult |
| MCP 工具 | `MCP · docs / search · 状态`，默认折叠 | 参数、文本/JSON 结果、错误、截断与远端结果未知说明 | 模型 call_id，server/tool 来自宿主 origin |

成功标题不再写「已加载」。加载只表示正文已进入模型上下文，不能代表任务完成。后续 MCP/bash/read 等仍是独立工具调用，不按时间邻接虚构父子关系。MCP 和 Skill 记录均打断本地 Read/List/Search 活动组；后续真实本地读取可以形成新的活动组。远端只读 hint 不改变这一规则。

模型加载沿 ToolResult.display 保存 SkillDisplay；MCP 沿同字段保存 McpDisplay。UserItem 增加可选 skill_invocation，content 保留完整模型正文，元数据保存原始 slash、来源和预览。所有展示快照带版本、总计最多 16 KiB，并有截断标记；不重复保存全部正文。types 层定义 User 展示类型，不能依赖 tools 形成依赖环。UI 元数据不发送给任何 provider，不参与权限判断。

用户提交立即回显原始命令，并插入一张独立 Skill 工具卡（TUI `load_skill`，`call_id = skill:{prompt_id}`）；按 prompt_id 更新该卡。历史仍是一条带 `skill_invocation` 的 UserItem，不伪造 ToolResult。未知名/加载失败/排队取消不产生伪造的成功 UserItem、不发模型请求；当前 UI 显示关联命令的失败通知，首期这些未入历史的通知不跨 resume 保留。成功项从保存的展示快照恢复，不解析正文分隔符、不访问当前 Skill 文件。展示快照是原始 SKILL.md（含 YAML，最多 16 KiB）；模型正文仍是去 frontmatter 并展开模板后的 content。旧 UserItem 没有元数据时维持原样展示。

### U2 所有调用路径有可见终态

完整模型调用一经接收，预检前按 call_id 创建准备条目。Skill 注册元数据必须绑定与 loader 相同的 catalog Arc；prepare_access 返回真实 Read 路径和固定 name/path/hash/source 的 PreparedSkillCall。解析错误直接失败，不能以空访问列表继续；权限批准与执行使用同一准备结果，期间文件变化仍按 hash 拒绝。阶段为 Preparing / AwaitingPermission / WaitingForExecution / Running；终态为 Succeeded / Denied / Cancelled / TimedOut / Failed / Skipped。未进入适配器前不得显示为已执行。

策略拒绝、用户拒绝、非法参数、等待锁取消、任务异常和前项拒绝导致的跳过，都经逐调用完成协调器及时发送一次终态并保存同一 outcome/display。完成协调不能等待整批结束、按顺序等待慢任务或被后续权限对话阻塞；已完成的 B 必须在慢 A 结束前显示完成。历史写入仍按模型原调用顺序进行，事件及时发送不表示磁盘写入已完成。ToolResultItem 增加可选 outcome，与既有 ok 一致；旧记录仍从 ok 和现有兼容逻辑恢复。正常完成不能从执行器与归集器重复发送事件；持久化失败单独报告。ToolRunResult 增加结构化 outcome，贯穿 adapter、Slot、事件和历史；旧构造函数依据 ok 设置 Succeeded/Failed，新的终态构造函数从 outcome 推导 ok，禁止从摘要、错误文本或 display 反推状态。

权限卡、准备卡和运行卡按 call_id 更新同一条记录；预检前的 Prepared 事件已创建条目时，权限预览不得再 push 一张卡。没有 Started 的 Finished 也能形成终态记录。重复终态幂等，终态后的迟到阶段/输出不得复活 spinner。最终摘要对 MCP/Skill 也更新，不能沿用仅处理内置工具的名称白名单。取消/断连在可能已发出 RPC 时显示“远端结果未知”，不声明副作用被撤销。

### U3 异步操作保持 UI 可响应

reconnect/reload 立即返回 operation_id 加 completion 接收端；用户 Skill 提交带 prompt_id。由 session_ui 主 select 消费；不能在 render 或输入处理分支等待整个连接/turn 完成。actor 管理后台操作，保留取消和退出处理。首次 MCP initialize 与手动 reconnect/reload 是会话级受监督操作，不占用 RunningTurn，不在 actor mailbox 上 await 网络。actor `run()` 在第一次 `recv` 之前启动 Initialize，会话 handle 一返回就可以是 Connecting；随后入队的 Prompt 不会赶在握手启动之前被处理。用户 turn 的 Preparing：先登记 RunningTurn；若 catalog dirty 且没有 in-flight refresh 则启动刷新；再等待已在进行的 initialize/refresh，以及用户 Skill 加载。等待使用本轮 turn cancel；不能在登记 RunningTurn 之前阻塞 actor。用户 Skill 加载成功且未取消后才分配 prompt_index、开启 rewind checkpoint 并保存一次 UserItem，再进入采样；失败不写已加载正文。操作期间新冲突操作回复 Busy。状态查询只读缓存快照，不等待网络。

扩展状态事件带 session epoch、operation_id、generation；clear/resume 使旧 epoch 失效，旧任务须清理，迟到事件不能改变新会话。列表和连接状态不伪造对话消息或模型工具调用。测试必须在 fixture 挂起期间验证输入/取消得到处理。

### U4 回放、布局和交互验收

实时与恢复后必须保持身份、终态、摘要和有界预览一致；不要求恢复临时 spinner 或未持久化的展开选择。未知/损坏展示版本退回通用安全显示，回放不能赋权或发起连接。标题、参数、结果均处理终端控制字符；配置凭据、headers/env、config fingerprint 不进入展示快照。

独立卡与用户 Skill 详情接入已有键盘/鼠标折叠、hit-test、复制和滚动锚点机制。自动测试覆盖 40/80/120 列、中文、长路径、截断、展开后更新、同名不同 ID、活动组边界、清理旧焦点、resize，以及保存后修改/删除 Skill 文件的回放。MCP T6a 和 Skill T10a 的自动验证是各自交付门槛，不能以末尾手测替代。真实 renderer 的联合测试放在 CLI 内部测试模块；shell 联合测试验证协议/权限/事件/持久化，不反向依赖 CLI。配置装配须在 CLI lib.rs 的 run 中接入 SessionWiring，覆盖交互/headless、新建/resume 及 clear 的会话工厂。

## 8. 验收清单与计划映射

| ID | 验收情境 | 对应任务 |
| --- | --- | --- |
| A1 | 无配置启动无额外进程/请求；无模型可调用 Skill 时为 9 个内置工具（含 `todo_write`，不含按需的 `load_skill`）；旧 config/会话兼容 | T1、T6、T8、T10、T11 |
| A2 | 两个 stdio 同名原始工具互不串路由；非法/过长名与内置碰撞不覆盖 | T1、T3 |
| A3 | HTTP 带显式 token 成功，401 显示 AuthRequired，模型 provider key 不外泄 | T4 |
| A4 | 多页完整发现、重复游标/重名/超限可诊断，失败刷新不保留过时工具 | T3、T5 |
| A5 | Deny 高于 bypass；MCP 默认 Ask；非交互不挂起；grant 不跨配置 | T2、T6 |
| A6 | 取消/超时/退出/clear/reconnect 清理进程，远端调用不自动重试 | T3、T5、T6 |
| A7 | structuredContent/isError/UTF-8 截断/超大解码消息正确 | T3、T4 |
| A8 | Skill 覆盖、ignore 回退、disabled 不回退、去重和链接边界确定 | T7 |
| A9 | YAML/BOM/多行、invocation 真值表、模板非递归、文件变更拒绝 | T7、T8 |
| A10 | 模型与 slash 共用加载器，内置 slash 优先，引用脚本不会自动执行 | T8、T10 |
| A11 | 当前目录进入预算；compact 后可再加载；resume 不改历史正文 | T9、T10 |
| A12 | Chat Completions/Responses/Messages 都通过一轮 MCP 和一轮 load_skill mock 测试 | T11 |
| A13 | 用户 Skill 实时/回放只默认展示原始命令和加载摘要，模型正文完整 | T0、T9、T10、T10a |
| A14 | MCP/Skill 身份、摘要、结果预览在权限/执行/回放一致，UI 元数据不进入 provider | T0、T6a、T8、T10a |
| A15 | 预检拒绝/取消/跳过均有且仅有一条结构化终态；慢 A 不阻塞快 B 展示，未执行工具无 RPC | T0、T2、T6a |
| A16 | 首次初始化（含无 turn）/自动刷新/reload/Skill Preparing 可取消，无意外采样，旧会话事件无效 | T0、T5、T6、T6a、T10 |
| A17 | 已加载不等于任务完成，后续工具独立展示且不跨 MCP/Skill 合并活动组 | T8、T6a、T10a |
| A18 | 窄终端、折叠、选择复制、回放、焦点与滚动锚点通过自动化回归 | T6a、T10a、T11 |

T11 验收勾选（2026-09-09，loopback fixture / scripted sampler；无真实 MCP 登录）：

- A1–A12：`cargo test -p nanobuild-shell --test extensions_e2e` 通过（含无配置 8 工具、三 provider × docs__echo/load_skill、Skill 后 MCP Ask/Deny、startup/tool cancel、repeat cursor、stale refresh、compact/reload、resume/clear 回收、HTTP loopback、fixture_fault）。
- A13–A18：T6a/T10a 自动化套件加 `cargo test -p nanobuild extensions_e2e_tests` 通过（模型 load_skill → MCP 允许/拒绝与用户 slash 的实时/JSONL 回放）。窄终端 40/80/120 列为自动回归，不是手工 TUI。
- 未验证：OAuth/真实 MCP 登录、交互 TUI 手测（`/mcp` reconnect、`/skills reload`、Ctrl-C、clear、resume、窄终端目测）。

## 9. 后续阶段及评审重点

先完成 T0 展示与事件契约，再交付 T1–T6 加 T6a 的 MCP，随后交付 T7–T10 加 T10a 的 Skill，最后 T11 联合回归。Skill 发现/解析本身可独立验收，既不依赖外部服务，也不要求先实现 OAuth。

下一阶段的价值顺序：OAuth 与凭据存储 → 大工具目录按需发现 → Skill watcher/生态兼容 → resources/prompts 与多媒体结果。每一阶段重新写独立 spec，不把这些作为首期隐藏验收项。

评审时主要确认首期范围是否合适：原生目录命名、command/url 配置格式、默认 MCP Ask、拒绝非法限定名、仅手动 Skill reload，以及暂不支持 OAuth。这些已给出可执行默认方案，不是实施中临时补齐的空白。
