# Tandrio

[English](README.md) | [简体中文](README.zh-CN.md)

轻量命令行编码助手。在 git 仓库里输入 `tandrio`，即可读代码、改文件、跑命令。默认进入会话界面；`-p` 走无头单次调用。

Tandrio 是一组小 crate 组成的 Cargo workspace。会话界面和无头模式都只通过 `SessionHandle` 跟 agent 通信；协议转换关在 sampler 里。

## 功能

- 会话界面（全屏 TUI：斜杠 `/` 浮层、Tab 补全、权限单键、顶栏 token；需要 TTY）与无头 `-p`
- 单一端点配置，三种请求形状：Chat Completions、Responses、Messages
- 八个内置工具：只读三工具 `read_file`、`list_dir`、`grep`（自动放行）；`write_file`、`search_replace`、`bash`（需确认）；`get_task_output`、`kill_task`（自动放行）。仅当目录里至少有一条模型可调用 Skill 时才加入 `load_skill`
- 从个人 `~/.tandrio/config.toml` 启动 MCP stdio / Streamable HTTP 服务器（默认 Ask；`/mcps` 打开居中浮窗列出状态，可搜索、按组折叠；`/mcps reconnect <server>` 在空闲时重连；`/mcp` 是隐藏别名）
- 本地 Skill：`.tandrio/skills`、`.agents/skills`、`~/.tandrio/skills`、`~/.agents/skills`（`/skills` 打开居中浮窗，可搜索、按组折叠；`/skills reload` 空闲时重扫，`/skills <name> [args]` 或 `/<name>` 调用；Space 写入 `[skills].disabled`）
- `--accept-edits` / `/accept-edits`：写/改自动过，bash 仍确认
- `--bypass` / `--yolo` / `--always-approve` 以及 `/always-approve` 跳过确认（不能越过 hard Deny / 写边界）
- 权限提问：`y` 一次 / `a` 本会话这条 / `n` 拒绝
- turn 中有文字时 Enter 入队，或在 `/steer` 开启时注入，且不立刻画用户气泡；`/steer` 写配置；有文字时 Ctrl+Enter / Ctrl+O 注入；turn 进行中空 Enter / Ctrl+Enter / Ctrl+O 立即 send now 队首；`/queue` 或空输入 ↑ 查看（`e` / `d` / `j` / `k` / Enter send now）；Ctrl-C 丢整队，Send now 只取消当前 turn
- `bash` 跨调用保留 cwd 与 export；`background` / `block_until_ms`；输出流式打印
- `/compact [焦点]`：整段替换压缩，留下系统提示、最后一条用户消息、该轮预算内的 working tail（约 16k token 的 assistant/tool）、从磁盘重注的 `AGENTS.md` 正文，以及续做摘要。后台任务 id 和最近改过的文件路径也会写回 reminder。更早的工具原文丢掉。用量到窗口 85% 自动压缩。压缩后若工具输出再次超过窗口，同一轮最多再压一次。确定性压不瘦时本会话不再自动压缩，直到 rewind、换模型或手动 `/compact`。压缩只瘦模型上下文，`/rewind` 仍可回到压缩前的 user 轮次；工作区文件不变。
- `/rewind` 打开 turn picker（默认最近一轮）；压缩后仍可回到被丢掉的历史轮次。工作区文件保持不变
- `--resume` 按当前工作目录续上最近一份有 User 回合的 JSONL 会话
- 目标平台：macOS / Linux（Windows 不是第一版目标）

## 子代理

子代理使用独立上下文，共享项目目录，并继承创建当时已经生效的配置与权限。它不复制父会话的完整历史。深度为 1，子代理不能再派生子代理。同时驻留的运行时最多 4 个，创建中的预约也计入这 4 个。每一段任务最多 100 个模型采样循环。运行中的 steer 计入当前这一段；排队的后续任务，或空闲之后开始的新回合，各自重新计算 100 次。

父会话可以调用五个子代理工具：

- `spawn_subagent` 接受初始任务并返回子代理身份，不等待任务做完。
- `send_subagent_message` 发送后续任务。`delivery` 为 `steer` 或 `queue`，默认 `steer`。steer 在下一个安全点进入当前回合，且不取消该回合。queue 排到后面的回合。
- `wait_subagent` 只接收超时。它返回身份和当前聚合状态，不返回结果正文。
- `interrupt_subagent` 取消当前回合。它不发布 `Interrupted`，也不释放驻留名额。
- `list_subagents` 列出本会话的子代理及其当前状态，不含结果正文。

`wait_subagent` 不是 `get_task_output`。`get_task_output` 只等待后台 Bash。正的超时会等到每一个被请求的 Bash 任务结束。Bash 的默认超时是 0。子代理 id 和 Bash 任务 id 不能互换。

`wait_subagent` 先领取已有积压，然后再等待。超时为 0 且没有积压时立即返回。默认超时是 10000 毫秒，最大 300000 毫秒。每一段任务结束都在父转录里写一条通知，即使后面还有排队任务。这条通知是该段的结果。wait、列表、快照和 interrupt 报告当前聚合状态；只要还有任务，状态就保持运行中。父通知不会唤醒父模型。

空闲的已完成或失败运行时可以卸载。之后再发送会把它装回，但只有原配置能够重建时才可以。配置重建失败时错误是 `not_resumable`。打断之后，卸载一个已取消的代理会让它不可再恢复。

父回退的目标范围若含 `CheckpointTaint::Subagent`，整次回退拒绝，子代理继续运行。干净的回退只恢复对话和用量，不恢复工作区文件。内部停止不清除旧的检查点标记，也不撤销文件。删除父会话会移除该父会话的子记录。

## 环境

- Rust **1.88.0**（见 `rust-toolchain.toml`）
- `grep` 需要 PATH 上的 `rg`（ripgrep）；可用 `RG_BIN_PATH` 覆盖
- OpenAI 兼容端点或 Anthropic Messages 的 API key（无鉴权的本地服务不需要，配置 `auth_scheme = "none"` 即可）

## 安装

```bash
cargo install --path crates/tandrio
```

在仓库里直接跑：

```bash
cargo run -p tandrio -- [选项] [PROMPT]
```

### 更名后的升级

项目展示名称为 Tandrio，命令和 Cargo 包名为 `tandrio`。
使用 `cargo install --path crates/tandrio` 重新安装，将环境变量前缀改为
`TANDRIO_`，包括 `TANDRIO_API_KEY` 和 `TANDRIO_HOME`。
将原来的用户目录复制到 `~/.tandrio`，以保留 `config.toml`、`sessions/`、
`skills/` 和 `AGENTS.md`；项目内的 skills 移到 `.tandrio/skills`。
程序不会自动迁移已有文件。会话查找仍使用工作目录的规范路径，复制会话后
请保持项目检出目录路径不变，以便继续找到原来的会话。

历史子代理记录仍保存原配置文件的绝对路径和原凭证环境变量名，复制会话
历史不会更新这些引用。若原配置或变量已不可用，恢复旧子代理可能报
`source_missing` 或 `credential_missing`。需要继续使用旧子代理时，请保留
原配置路径及其引用的环境变量；也可以在升级后于 Tandrio 中创建新的子代理。

## 快速开始

```bash
export TANDRIO_API_KEY=...
tandrio
tandrio "这个 crate 做什么？"
tandrio -p "总结 src/lib.rs"
tandrio --bypass -p "列出顶层模块"
tandrio --resume
tandrio --resume <id>
```

旗标：

| 旗标 | 含义 |
| --- | --- |
| `-p` / `--print` | 无头：跑一轮 prompt，打印最终助手文本后退出 |
| `--accept-edits` | 写/改自动过，bash 仍确认 |
| `--bypass` / `--yolo` / `--always-approve` | 跳过写文件 / 替换 / bash 的确认 |
| `--resume [id]` | 续上该 cwd 最新一份有 User 回合的会话，或指定 id |
| `--max-turns N` | 第 N 次模型采样仍返回工具调用时结束；默认不限次数 |
| `--api` | `chat_completions`（默认）、`responses` 或 `messages` |
| `--base-url` | API 根地址 |
| `--model` | 模型 id |
| `--context-window TOKENS` | 自动压缩使用的本地模型上下文预算 |
| `--max-completion-tokens TOKENS` | 每次模型响应请求的最大输出 token 数 |
| `--auto-compact-threshold PERCENT` | 达到上下文窗口百分之多少时压缩（默认 85） |
| `--acp` | 用 stdio 上的 ACP 代替 TUI 或 `-p`。不能和 `-p`、位置提示、`--resume`、`--acp-login` 一起用 |
| `--acp-state-dir PATH` | ACP 配置和会话文件的绝对目录。必须和 `--acp` 一起用 |

`tandrio --acp` 是给编辑器用的 agent。stdout 只有 ACP JSON。Zed 命令、状态目录、权限、helper、会话和能力 fallback 见 [docs/acp/usage.md](docs/acp/usage.md)。`--acp-login` 是单独的终端凭据提示，不是 ACP 会话。对 binary、仓库内 SDK 参考客户端和真实 IDE 实际跑过什么，分开记在 [docs/acp/interop.md](docs/acp/interop.md)。真实 IDE 没有验证通过。

交互模式是全屏 TUI，要求 stdin 和 stdout 都是 TTY（否则用 `-p`）。输入 `/` 打开斜杠浮层（Tab 补全；模糊匹配，参数有幽灵字；`/help`、`/always-approve`、`/accept-edits`、`/new`、`/resume`、`/delete`、`/compact [焦点]`、`/rewind`、`/mcps`、`/skills`、`/copy`、`/status`、`/model`、`/effort`、`/rename`、`/queue`、`/steer`、`/settings`、`/exit`；`/mcp` 是隐藏别名）。`/clear` 保留为 `/new` 的兼容别名。`/quit` 是 `/exit` 的隐藏别名。`/help`（空输入时 `?`，或 Ctrl+.）打开居中浮窗（可搜索、按组折叠），不再把目录 dump 进 transcript。`/always-approve` 和 `/accept-edits` 再跑一次即关闭。`/delete` 会二次确认，删除当前会话历史及 sidecar，然后返回 shell。Shift-Enter 或 Alt-Enter 插入换行，行尾 `\` 也可继续多行 prompt；输入框最多增长到六行，编辑或粘贴长 prompt 时会保持光标可见。`@` 提及工作区文件，提交时把内容交给模型；超限或二进制会跳过并以 toast 提示。turn 中有文字时 Enter 入队，或在 `/steer` 开启时注入，且不立刻画用户气泡；`/steer` 写配置；有文字时 Ctrl+Enter / Ctrl+O 注入；turn 进行中空 Enter / Ctrl+Enter / Ctrl+O 立即 send now 队首。`/queue` 或空输入 ↑ 查看（`e` 编辑、`d` 删、`j`/`k` 重排、Enter send now）。Ctrl-C 取消当前 turn 并丢队列；Send now 只取消当前 turn。Ctrl-R 打开 resume 列表。工具活动使用紧凑摘要；运行中的工具会显示蓝色波动强调色和 `running` 标签，目录及流式输出预览最多显示 8 个可视行。工具权限叠层：`y` 一次 / `a` 本会话这条 / `w` Always / `n` 或 Esc 拒绝（不必按 Enter）。`/rewind` 打开 turn picker（↑/↓、PageUp/PageDown、Enter、Esc）；`/rewind N` 跳过 picker 直接确认。确认用 `y` 或 `n`。`/resume` 按最后一次 `/rename` 的标题（否则第一句用户话）和相对 mtime 用近全屏浮窗列出其它会话（可搜索，可用 ←/→ 展开详情）；打字过滤，`d` 再 `y` 删除列表中的会话（不是当前会话）。`/copy`（或 `/copy last`）打开助手回复卡片（新到旧），复制选中条的完整 content。`/status` 打开只读会话卡（model、permission、tokens、session id、cwd、endpoint host）。`/model` 列出 `config.toml` 里的模型（打开时重读；选择器不从 `{base_url}/models` 填充），仅切换当前会话、不写回文件；`/model <id>` 在 id 在名单中或等于当前模型时不打开卡直接切换。`/effort` 改当前会话的思考档，并写回 `config.toml` 中该模型的 `thinking_level`，下次启动该模型时使用这一档。`/settings` 打开居中的偏好浮窗。权限模式只改本会话。Follow-up、启动用的 `model`、自动压缩阈值、Run 和 Edit 卡片、时间戳、主题写回 `config.toml`。`/rename [title | --reset]` 设定 resume 列表标题（取最后一次 `/rename`，否则第一句用户话）；无参数打开输入卡。用户消息第一行右侧显示钟点（回放用 `created_at`，旧会话可能没有）；助手正文不显示。Timestamps 为 off 时全部隐藏。顶栏在收到用量后显示 used / window token；该数值在自动压缩阈值变为警告色，接近窗口耗尽变为错误色。footer 会随叠层补上操作 hint。

Ctrl+V / Alt+V 粘贴剪贴板中的图片。若一次粘贴的内容只是图片路径，这些文件会作为附件加入。`read_file` 与 MCP 的图片块发送的是适配后的快照。在 Chat Completions 上，工具图片被放进随后的一条用户消息，这条消息是不受信任的工具输出。粘贴的工作区路径如果后来消失，下一次请求会失败，直到该文件被恢复，或用 `/rewind` 移除包含该引用的回合。对含图片的回合执行 `/rewind` 时只把文字放回输入框，图片需要重新附加。以上并不保证对每个模型或每个端点都成立。

## 配置

一般配置优先级：**命令行旗标 > `TANDRIO_*` 环境变量 > `~/.tandrio/config.toml` > 内置默认值**。对于 `context_window` 和 `max_completion_tokens`，若用户未在前三层显式配置，Tandrio 会先从 `{base_url}/models` 自动发现，未发现时再使用内置默认值。

`/settings` 会写入 `follow_up_behavior`、`model`、`auto_compact_threshold_percent`、`theme`、`run_edit_cards` 和 `show_timestamps`。下次启动时命令行旗标和 `TANDRIO_*` 仍然优先。

API key 不走命令行，只来自 `TANDRIO_API_KEY` 或 toml 里的 `api_key`。配置 `auth_scheme = "none"` 时不需要 key，也不会发送任何鉴权头。

```toml
# ~/.tandrio/config.toml
api = "chat_completions"          # 或 "responses" / "messages"
base_url = "https://api.x.ai/v1"
api_key = "..."
model = "grok-4"
context_window = 256000
max_completion_tokens = 8192
auto_compact_threshold_percent = 85

# theme = "oscura"                 # 或 "terminal"
# run_edit_cards = "expanded"      # 或 "collapsed"；只作用于 bash 和 search_replace
# show_timestamps = "on"           # 或 "off"；只打在每条用户消息上

# 可选的 provider 兼容字段
# auth_scheme = "bearer"          # "bearer" / "x_api_key" / "none"；默认跟随 api
# extra_headers = { "anthropic-version" = "2023-06-01" }
# env_http_headers = { "x-tenant-token" = "TENANT_TOKEN" }   # 请求头名 -> 环境变量名
# query_params = { "api-version" = "2024-05-01" }            # 合并进每个端点 URL
# model_discovery = true          # 设为 false 完全跳过 {base_url}/models
# models_url = "https://catalog.example/v1/models"           # 独立的模型目录地址
# models_inherit_request_config = false                       # 信任跨域目录并发送推理凭据
# include_stream_options = true   # 拒绝 stream_options 的服务可设为 false

# 没有 [[providers]] 时，这是隐式 provider 的 /model 名单（不是 {base_url}/models）。启动仍用顶层 `model`。
# [[models]]
# id = "grok-4"
# name = "Grok 4"                   # 可选；缺省等于 id
# # context_window = 256000         # 可选；切换时覆盖自动发现
# # max_completion_tokens = 8192
# [[models]]
# id = "grok-3"
# name = "Grok 3"

# 具名 provider。文件里没有 [[providers]] 时，仍是上面的隐式这一家。
# [[providers]]
# id = "xai"
# api = "chat_completions"         # 或 "responses" / "messages"
# base_url = "https://api.x.ai/v1"
# api_key = "..."
# [[providers.models]]
# id = "grok-4"
# name = "Grok 4"                   # 可选；缺省等于 id
# input = ["text", "image"]
# reasoning = true                  # 仅此时 thinking_level_map 生效
# [providers.models.thinking_level_map]
# low = "low"
# medium = "medium"
# high = "high"

# 默认：敏感 read/edit deny 开启、写边界开启、bash 不受限（无 OS sandbox）。
# [[permission.rules]]
# action = "deny"          # 缺省即 deny；只写 tool = "read" 且缺 pattern = 拒绝全部 read
# tool = "bash"            # any / bash / edit / read / mcp
# pattern = "rm *"
# [[permission.rules]]
# tool = "mcp"
# pattern = "docs__search"
# action = "allow"
# [permission]
# disable_default_deny = false
# [workspace]
# writable_roots = ["/tmp/extra"]
# enforce_boundary = true
# bash_requires_sandbox = false  # true 时无 sandbox 即拒绝全部 bash，包括 --bypass

# MCP 服务器只来自个人配置（不读仓库 .mcp.json）。每个服务器必须且只能设置 command 或 url。
# 无效条目单独诊断并跳过，不影响其他有效服务器。
# [mcp_servers.files]
# command = "node"
# args = ["/absolute/path/server.js"]
# cwd = "/absolute/path/workspace"   # 相对 cwd 相对于配置文件目录解析
# enabled = true                     # 默认 true
# startup_timeout_sec = 10           # 1..=3600；默认 10
# tool_timeout_sec = 60              # 1..=3600；默认 60
# env = { MODE = "readonly" }
# env_vars = ["FILES_TOKEN"]         # 从宿主环境取值；缺失是该服务配置错误
# [mcp_servers.docs]
# url = "https://mcp.example.com/mcp"
# bearer_token_env_var = "DOCS_TOKEN"
# headers = { "X-Tenant" = "example" }

# [skills]
# enabled = true
# paths = ["~/team-skills"]
# ignore = ["/absolute/path/team-skills/legacy"]
# disabled = ["deploy"]
```

| 环境变量 | 默认 |
| --- | --- |
| `TANDRIO_API_KEY` | （`auth_scheme = "none"` 时不必填） |
| `TANDRIO_BASE_URL` | `https://api.x.ai/v1` |
| `TANDRIO_MODEL` | `grok-4` |
| `TANDRIO_CONTEXT_WINDOW` | `256000` |
| `TANDRIO_MAX_COMPLETION_TOKENS` | `8192` |
| `TANDRIO_AUTO_COMPACT_THRESHOLD` | `85` |
| `TANDRIO_HOME` | `~/.tandrio`（用户级 Skill 在 `$TANDRIO_HOME/skills`） |

鉴权默认值：Chat Completions / Responses 用 Bearer；Messages 用 `x-api-key`。`auth_scheme` 可覆盖默认值，因此要求 Bearer 的 Messages 中转站、或非 Anthropic 的 `x-api-key` provider 都能正确接入。provider 专属请求头均需显式配置：直连 Anthropic Messages 时需设置 `extra_headers = { "anthropic-version" = "2023-06-01" }`。配置请求头会按大小写不敏感的名称覆盖自动生成的鉴权头；`env_http_headers` 也会覆盖 `extra_headers` 中同名项。它的值是启动时解析的环境变量名，变量缺失会报配置错误。配置的 query 参数会覆盖 `base_url` 中同名 key。

`context_window` 是客户端本地预算，应设置为服务端模型真实支持的输入与输出总长度。自动发现会按当前 `model` 匹配 OpenAI 兼容模型目录，并识别 grok-build 风格的 `contextWindow` / `context_window`、vLLM 的 `max_model_len`，以及相应的最大输出字段。设置 `model_discovery = false` 可完全跳过目录请求；设置 `models_url` 可让发现请求访问与推理 `base_url` 不同的目录地址。同源目录会继承推理鉴权、请求头和 query 参数；跨域目录默认不会收到这些信息，只有确认目录可信时才应设置 `models_inherit_request_config = true`。直接写在 `models_url` 中的 query 参数始终保留。会话创建不会等待自动发现；sampler 会在处理首个已排队请求前完成目录解析，同时仍会立即处理取消命令。模型目录不可用、没有匹配模型或没有能力字段时会静默回退；显式配置始终优先于自动发现。每次请求还会按估算的剩余上下文限制已配置或已发现的最大输出，并为 provider 的聊天模板保留安全余量。上下文超限错误会触发一次历史压缩，但不会从推理响应头或错误文本反向修改模型能力。输出侧 token 截断会单独报错，不会触发历史压缩。

没有 `[[providers]]` 的文件仍是隐式这一家 provider：顶层连接键和 `[[models]]` 都属于它。`[[providers]]` 用来登记具名 provider；每一家重复那些连接字段，模型写在 `[[providers.models]]` 下。具名 provider 的密钥用自己的 `api_key`；没写 `api_key` 时用 `api_key_env`。`TANDRIO_API_KEY` 仍只补给隐式 provider。`/model` 的选择器来自该文件，不从 `{base_url}/models` 填充。隐式 provider 缺 `[[models]]` 时名单只有当前会话模型一行。`/model` 只改当前会话，不写回文件。`/effort` 改当前会话，并把选中的档写回该模型的 `thinking_level`，下次启动从这里开始。条目上可选的 `context_window` / `max_completion_tokens` 在切换时作为用户覆盖生效；否则 `model_discovery` 仍可只为**已选中**模型补窗口。

会话落盘：

```text
~/.tandrio/sessions/<cwd-sha256 前 16 位十六进制>/<uuidv7>.jsonl
```

`--resume` 按 mtime（同毫秒再按文件名）取该目录最新一份**有 User 回合**的文件；`--resume <id>` 按完整 stem 或唯一前缀选会话，空文件也可以。加载时用**当前**渲染的 system prompt 替换历史第一条 `System`（日期、cwd、`AGENTS.md` 可能已变）。无头续最新会话：`tandrio --resume -p "..."`。会话里 `/resume` 只列出该 cwd 里有 User 回合的会话（标题来自最后一次 `/rename`，否则第一句用户话，副标题是相对 mtime）。可用 ←/→ 展开会话详情。已经堆着的 Untitled 空文件仍留在磁盘上，但不进列表。叠层里打字按标题过滤；`d` 再 `y` 删除选中的列出会话及其 sidecar。启动后若从未发送 User 就 `/resume` 切走或退出，这份空 JSONL 会被删除；在空会话上 `/new`/`/clear` 会复用当前文件，不会再建一份。rewind sidecar（`*.jsonl.rewind_points`）不是会话。

JSONL 会话在第一次写入 route 之前保持 header 1 或 2，然后原子写成 header 3。usage meta sidecar 仍是 schema 2。header 大于 3 会被拒绝，文件保持原样。

Token usage：只有 **Complete** 的 provider 用量才建立权威上下文基线。**Partial** 或 **Missing**（包括全 0 的 Complete）回退本地估算。`/compact` 后仍保留按比例缩放的 Complete 基线（`Some`）；rewind 按剩余 items 重播种并丢掉基线。

Provider opaque state（Messages thinking signature、Responses 原始 output item）按原始词法字节持久化，且只对同一 provider scope（backend + provider id + model）回放。同 backend 换 provider 或 model 不会回放外来 reasoning。

`/rewind` 列出可回到的 user prompt（含压缩前写入 sidecar 的历史轮次），默认选最近一轮。确认是卡片（`y` / `n` / Esc），不写入 transcript。成功以 toast `rewound` 提示，只截断会话历史，工作区文件不变。未完成的 rewind 事务从 journal 恢复。

### MCP

MCP 服务器只写在个人 `~/.tandrio/config.toml`。本版本不读仓库 `.mcp.json` 或项目配置。若要跑项目本地的服务器，在个人配置里给该条设置 `cwd`。

每个表名是 **server id**：ASCII `[A-Za-z0-9_-]+`，不得含 `__`，与工具名拼成 `<server>__<tool>`（两段、合计最多 64 字符）。模型看到的是这个限定名；发给服务器的仍是原始 tool name。

`/mcps` 列出缓存中的状态、工具数量和最近一次脱敏错误，不会触发连接。`/mcps reconnect <server>` 仅在空闲时重连该服务器；正在运行的 turn 或已有扩展操作会返回 `busy`。`/mcp` 是隐藏别名。Connecting 时 Ctrl-C 仍可取消。状态、错误、Debug 和 JSONL 持久化文件都不包含 URL query、头值、环境变量值、bearer token 和配置指纹。

每个服务器必须且只能设置 **`command`（stdio）或 `url`（Streamable HTTP）**。未知字段、非法名、空 command/url、超时越界会跳过该条并留下诊断，其他服务器继续启动。TOML 语法错误仍会让整份配置失败。

```toml
# ~/.tandrio/config.toml

# stdio：拉起本地进程。command 是可执行文件，不是一段 shell。
[mcp_servers.files]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/absolute/path/workspace"]
cwd = "/absolute/path/workspace"   # 相对 cwd 相对于配置文件所在目录解析
enabled = true                     # 默认 true
startup_timeout_sec = 10           # 1..=3600；默认 10
tool_timeout_sec = 60              # 1..=3600；默认 60
env = { MODE = "readonly" }        # 显式值；覆盖同名继承项
env_vars = ["FILES_TOKEN"]         # 从宿主环境拷贝这些名字；缺失是该服务的配置错误

# HTTP：只支持 Streamable HTTP。token 来自环境变量，不要写进 toml。
[mcp_servers.docs]
url = "https://mcp.example.com/mcp"
enabled = true
bearer_token_env_var = "DOCS_TOKEN"
headers = { "X-Tenant" = "example" }
startup_timeout_sec = 10
tool_timeout_sec = 60
```

| 字段 | 适用 | 含义 |
| --- | --- | --- |
| `enabled` | 两者 | 默认 `true`。`false` 列为 `disabled`，不连接。 |
| `command` / `args` | stdio | 可执行文件与 argv，不做 shell 展开。 |
| `cwd` | stdio | 子进程工作目录。默认是会话 cwd。相对路径相对 `config.toml` 所在目录。 |
| `env` | stdio | 额外环境变量，覆盖同名继承项。 |
| `env_vars` | stdio | 要从宿主拷贝的变量名。缺失或空值是该服务的配置错误。 |
| `url` | HTTP | 除 loopback 可用 `http://` 外必须 `https://`。禁止 URL userinfo。 |
| `bearer_token_env_var` | HTTP | 其值作为 `Authorization: Bearer …` 发送。 |
| `headers` | HTTP | 额外请求头。不会复用 sampler 的 API key、cookie 或 query。 |
| `startup_timeout_sec` | 两者 | 该服务握手 / 首次 `tools/list` 预算。 |
| `tool_timeout_sec` | 两者 | 每次 `tools/call` 预算。 |

stdio 子进程默认只继承 `PATH`、`HOME`、`USER`、`TMPDIR`、`LANG`、`LC_ALL`（Windows 另加 `SystemRoot`、`TEMP`、`PATHEXT`）。模型 API key 绝不继承。其余一律用 `env` 或 `env_vars`。

HTTP 限制：不跟随重定向，无 OAuth / 浏览器登录，无旧版 SSE。HTTP 401 显示为 `auth required`；403 是传输失败。token 放环境变量，不要写进 toml。

每个 MCP 工具默认权限是 **Ask**。`--accept-edits` 不会自动放行 MCP。显式 Deny 仍高于 `--bypass`。无头 `-p` 不等待 stdin：未满足的 Ask 会让该次工具失败。

```toml
[[permission.rules]]
tool = "mcp"
pattern = "docs__search"   # 完整限定名；`any` 也会匹配 MCP
action = "allow"
```

交互授权是一次，或「本会话始终允许这一工具」。改 command/args/cwd/env 的值/URL/headers 会使该 grant 失效。没有「整台服务器永久允许」按钮；更大范围请写规则 pattern。

会话里：

| 命令 | 作用 |
| --- | --- |
| `/mcps` | 列出缓存中的状态、工具数量和最近一次脱敏错误。不触发连接。 |
| `/mcps reconnect <server>` | 空闲时关闭并重连该服务器。turn 进行中返回 `busy`。 |

状态：`disabled`、`connecting`、`ready`、`failed`、`auth required`、`stopped`。Connecting 时 Ctrl-C 仍可取消。会话启动总预算 30 秒、并发最多 4；关闭等待 2 秒。`/rewind` 不能撤销远端 MCP 副作用。状态、错误、Debug 和 JSONL 都不包含 URL query、头值、环境变量值、bearer token 和配置指纹。

本版本没有：MCP resources/prompts/sampling、MCP Apps、音频原生转发、跨会话连接池，也不能用斜杠命令回写 MCP 配置。

联合自动化验证（2026-09-09）：`cargo test -p shell --test extensions_e2e` 与 `cargo test -p tandrio extensions_e2e_tests`，仅打 loopback `mcp_fixture_server` / `fixture_fault` 和脚本化的 Chat Completions / Responses / Messages。未连接真实 MCP 登录或付费模型。该次运行**没有**手动驱动交互 TUI 的 `/mcps` reconnect、`/skills review`、Ctrl-C、clear/resume 和窄终端布局。

### Skill

Skill 是含 `SKILL.md` 的目录。会话启动和 `/skills reload` 时发现。Tandrio **不会**下载 Skill，需要你自己把目录放到磁盘上。

扫描顺序（较近层覆盖较远层；同层 `.tandrio/skills` 优先于 `.agents/skills`）：

1. 从会话 cwd 沿祖先到 git root（没有 git root 时只扫 cwd）：每层先 `.tandrio/skills`，再 `.agents/skills`
2. `$TANDRIO_HOME/skills`（未设 `TANDRIO_HOME` 时为 `~/.tandrio/skills`）
3. `~/.agents/skills`
4. `[skills].paths`，按配置顺序

显式 `paths` 相对 `config.toml` 所在目录，`~/` 展开为用户 home。可以指向技能根目录，也可以指向单个 `SKILL.md`。目录遍历不跟随符号链接；显式根会先 canonicalize。

```toml
# ~/.tandrio/config.toml
[skills]
enabled = true
paths = ["~/team-skills", "/absolute/path/special/SKILL.md"]
ignore = ["/absolute/path/team-skills/legacy"]
disabled = ["deploy"]
```

| 字段 | 默认 | 含义 |
| --- | --- | --- |
| `enabled` | `true` | `false` 时不发现：没有目录、不注册 `load_skill`、斜杠短命令仍为未知。 |
| `paths` | 空 | 自动来源之后的额外根。 |
| `ignore` | 空 | 名称竞争**之前**的规范路径前缀过滤。被 ignore 的胜者可回退到更远的同名 Skill。 |
| `disabled` | 空 | 列表里仍显示胜者，但用户 slash 和 `load_skill` 都被拒绝。不回退。 |

新建一个 Skill：

```text
~/.tandrio/skills/review/SKILL.md
# 或在仓库里：
.tandrio/skills/review/SKILL.md
```

```markdown
---
name: review
description: 根据当前 diff 审核代码问题。
user-invocable: true
disable-model-invocation: false
---
阅读 $ARGUMENTS 中的 diff。
如有 ${SKILL_DIR}/references/checklist.md 可参考。
```

| Frontmatter | 默认 | 含义 |
| --- | --- | --- |
| `name` | 父目录名 | 先规范化再校验：`1..=64` 个 `[a-z0-9-]`，首尾不能是 `-`。ASCII 转小写；空格/下划线/其它非 `[a-z0-9]` 变成连字符。缺省或规范化后非法时用父目录名（同样规范化）。 |
| `description` | 正文第一个非标题段落 | 实际必填；空正文/空描述无效。最多 512 个 Unicode 字符。 |
| `user-invocable` | `true` | `/skills <name>` 和 `/<name>` 是否可用。 |
| `disable-model-invocation` | `false` | `true` 时不进模型目录，也不走 `load_skill`。 |
| `argument-hint` | 无 | 仅展示。 |

`allowed-tools`、`model`、`effort`、`context`、`agent`、`hooks` 以及 frontmatter 里的 `paths` 会记入「首期未应用」，绝不会赋权、换模型或执行。

`/skills` 列出名称、描述、来源和诊断；关闭的显示 `[disabled]`，开启的不画徽章；不开启模型 turn。`/skills reload` 仅在空闲时重扫，并按模型可调用条目 0↔N 原子增删 `load_skill`；运行中返回 `busy`。`/skills <name> [args]` 是显式入口（与 `/help` 同名的 Skill 只能这样调用）。`/<name> [args]` 仅在内置命令未命中且该名称用户可调用时生效。`/help` 始终是帮助。Skills 叠层上的 Space 会写入 `[skills].disabled`。

`$ARGUMENTS` 只替换一次为调用参数。`${SKILL_DIR}` 替换为 Skill 的 canonical 目录。没有命令替换，也没有 `$ARGUMENTS[n]` 展开。加载只通过现有 Read 策略读取该 `SKILL.md`（显式 Deny 始终有效，Ask 仍会提问）。脚本和参考文件不会自动跑；之后的 `read_file` / `bash` / MCP 仍走原来的权限链。

仅当目录里至少有一条模型可调用 Skill 时才注册 `load_skill`。system prompt 只列出这些条目的 name 和 description，不含正文。

会话里：

| 命令 | 作用 |
| --- | --- |
| `/skills` | 列出名称、描述、来源和诊断；关闭的显示 `[disabled]`，开启的不画徽章。不开启模型 turn。 |
| `/skills reload` | 空闲时重扫。turn 进行中返回 `busy`。 |
| `/skills <name> [args]` | 显式入口（与内置命令同名时必须用这条，例如 `help`）。 |
| `/<name> [args]` | 仅在内置斜杠未命中、且该 Skill 用户可调用时生效。`/help` 始终是帮助。 |

`/clear` 会重建 catalog。`/resume` 用当前目录做新加载，不改写历史里已保存的正文。`/compact` 丢掉旧正文后，模型可以再次 `load_skill`。

限制：每个根最多深度 8、10 000 个目录项，单文件 256 KiB，最终最多 256 个 Skill；模型目录块上限 64 KiB（超限禁用模型目录，用户 slash 仍可用）。没有 Skill 市场、文件监听或预装/插件包。

## 仓库目录

```text
tandrio/
├── Cargo.toml                 # workspace：members 与共享依赖
├── Cargo.lock
├── rust-toolchain.toml        # 钉死 1.88.0，带 rustfmt / clippy
├── rustfmt.toml
├── crates/                    # 全部库 crate 与二进制
│   ├── protocol/
│   ├── sampler/
│   ├── tools/
│   ├── mcp/
│   ├── skills/
│   ├── agent/
│   ├── chat/
│   ├── shell/
│   └── tandrio/             # `tandrio` 二进制
└── docs/
    └── superpowers/
        ├── specs/             # MVP 设计
        └── plans/             # 实现计划
```

每个 crate 是 `src/` 加上 crate 级 `tests/`（集成测试与库并列，不放进 `src/`）。

## Crate 依赖方向

箭头只允许向下，禁止反向。

库 crate：

```text
shell   → agent, chat, sampler,
                    mcp, tools, protocol
mcp     → tools, protocol
agent   → tools, protocol
tools   → protocol
chat    → protocol
sampler → protocol
```

`tandrio` 二进制是组合根：除了 `shell`，还直接依赖 `agent` / `chat` / `sampler` / `mcp` / `protocol` / `tools`（CLI 配置、续会话路径、`AgentDefinition`、`PermissionHandle` 实现）。库 crate 仍不得反向依赖二进制。

```mermaid
flowchart BT
  protocol[protocol]
  sampler[sampler] --> protocol
  tools[tools] --> protocol
  mcp[mcp] --> tools
  mcp --> protocol
  agent[agent] --> tools
  agent --> protocol
  chat[chat] --> protocol
  shell[shell] --> agent
  shell --> chat
  shell --> sampler
  shell --> tools
  shell --> protocol
  shell --> mcp
  bin[tandrio] --> shell
  bin --> agent
  bin --> chat
  bin --> sampler
  bin --> protocol
  bin --> tools
  bin --> mcp
```

`PermissionHandle` 的 trait 在 `tools`。二进制 crate 把会话界面或无头实现注入 `SessionActor`。因此 `tandrio` 依赖 `tools` 但不会成环。

## 各 crate 职责

| Crate | 职责 |
| --- | --- |
| `protocol` | 与协议无关的 `ConversationItem` / `ConversationRequest`；`ApiBackend`、`AuthScheme`；编码到 Chat Completions / Responses / Messages |
| `sampler` | `SamplerHandle` / `SamplerActor`，HTTP + SSE，仅在模型输出前重试 |
| `tools` | `Tool` trait、`ToolBridge`、八个工具、`PermissionHandle` |
| `mcp` | MCP stdio/HTTP 客户端、目录、`McpRuntime` |
| `agent` | `AgentDefinition`、`AgentBuilder`、`Agent`、system prompt 与 `AGENTS.md` |
| `chat` | `ChatStateHandle` / actor、JSONL 追加、`build_request`、会话路径 |
| `shell` | `AgentHost`、`SessionActor`、turn loop（stationarity + 可选 `--max-turns`） |
| `tandrio` | CLI、配置、会话界面、无头 `-p`、`tandrio --acp` |

### `crates/protocol`

内部对话类型 + 每种 backend 一个编码器。session 代码不按 API 形状分支。

```text
src/
├── lib.rs
├── types.rs                          # ApiBackend, AuthScheme
├── error.rs
├── conversation.rs                   # ConversationItem, ConversationRequest
└── conversation/
    ├── chat_completions.rs
    ├── responses.rs
    └── messages.rs
tests/
├── chat_completions.rs
├── responses.rs
├── messages.rs
└── fixtures/{chat_completions,responses,messages}/
```

### `crates/sampler`

出网 HTTP。`submit(request_id, ConversationRequest)` 是 fire-and-forget；每条 `SamplingEvent` 都带 `request_id`。

```text
src/
├── handle.rs / actor.rs / client.rs / config.rs / events.rs / retry.rs
└── stream/
    ├── chat_completions.rs
    ├── responses.rs
    └── messages.rs
```

### `crates/tools`

权限预检（解析、预览、deny、提问）仍按批次原始顺序逐个进行；预检通过后，同一批次里的自动放行只读工具（`read_file`、`list_dir`、`grep`）会重叠执行。同一路径的写/替换会串行；`bash` 不与其他变更工具并行。相对路径相对 cwd。默认 bash 可用（确认 / `--bypass`）；工具层路径 deny **不约束** shell。没有 OS sandbox：`bash` 仍可读被 deny 的路径（包括 `.env`）、写出 workspace。设置 `[workspace] bash_requires_sandbox = true` 才会在无 sandbox 时拒绝全部 bash（包括 `--bypass`）。`write_file` / `search_replace` 受 cwd 与 `writable_roots` 约束，workspace 外路径 hard deny，`--bypass` 不能越过写边界。`/rewind` 不会恢复工作区文件。默认敏感 Deny 只作用于 read/edit 工具（`**/.env`、`**/*.pem`、`**/.ssh/**` 等）。规则判定顺序 `deny > ask > allow`；缺省 `action = deny`，只写 `tool = "read"` 且缺 pattern = 拒绝全部 read。Ask 的 preview 与枚举不读文件内容；批准或 `--bypass` 只放行本次 call 的 canonical 精确路径（只有缺 `pattern` 的 Ask 才是 call-wide）。

```text
src/
├── tool.rs / dispatch.rs / bridge.rs / permission.rs / preview.rs / paths.rs
├── serde_lenient.rs                  # 模型常把数字 / 布尔写成字符串
├── schema.rs                         # 从 Args 类型 generate_schema
├── shell_state.rs / tasks.rs
└── implementations/
    ├── read_file.rs / list_dir.rs / grep.rs
    ├── write_file.rs / search_replace.rs / bash.rs / task_output.rs / kill_task.rs
    └── mod.rs
```

### `crates/agent`

```text
src/
├── config.rs      # AgentDefinition、PermissionMode、PromptMode
├── builder.rs     # AgentBuilder；ToolBridge 可注入
├── agent.rs       # 渲染后的 system prompt + Arc<ToolBridge>
└── prompt.rs      # 内置 prompt；AGENTS.md 从 ~/.tandrio 再从 cwd 走到 git 根
```

### `crates/chat`

一个会话一个 actor。每条 item 在 flush 成功后追加到 JSONL。缺 `ToolResult` 的 `tool_calls` 在加载和每次 `build_request` 时补成 `interrupted`。JSONL 与 usage meta 共用 `SCHEMA_VERSION = 2`。

```text
src/
├── handle.rs / actor.rs / commands.rs
├── persist.rs / compact.rs / usage.rs
├── rewind.rs / rewind_txn.rs
└── session_id.rs   # cwd 哈希、UUIDv7 文件名、按 mtime 取最新；跳过 rewind sidecar
```

### `crates/shell`

邮箱循环始终可收命令。收到 `Prompt` 后启动 `RunningTurn`；`Cancel` / `Shutdown` 不必内联等待整轮 turn。

```text
src/
├── host.rs         # AgentHost::new_session
└── session/
    ├── actor.rs / handle.rs / commands.rs / events.rs
    ├── spawn.rs / turn.rs / tool_calls.rs / compact.rs
    ├── rewind_cmd.rs / rewind_state.rs
    └── mod.rs      # RunningTurn、TurnCtx
```

### `crates/tandrio`（二进制）

```text
src/
├── main.rs / lib.rs / cli.rs / config.rs
├── session_ui.rs / input.rs / permission_ui.rs
└── headless.rs / permission_headless.rs
```

运行时路径：

```text
CLI  ─┬─ 无 -p → SessionUi
      └─ -p    → Headless
            两者只通过 SessionHandle
              send(Prompt | Cancel | Shutdown)
              subscribe() → mpsc SessionEvent   （第一轮 Prompt 前恰好一次）
            权限走注入的 PermissionHandle，不走 SessionEvent
                    │
                    ▼
              AgentHost::new_session
                    │
                    ▼
              SessionActor 邮箱
                Prompt → spawn RunningTurn
                  ChatStateHandle::build_request
                  SamplerHandle::submit
                  execute_tool_calls（PermissionHandle → ToolBridge）
                  持久化 ToolResult，继续 loop（stationarity / --max-turns）
```

## 运行时文件

```text
~/.tandrio/                         # 或 $TANDRIO_HOME
├── config.toml                       # MCP 服务器、[skills]、[[providers]] 和 [[models]] 写在这里
├── skills/                           # 用户级 Skill（每个目录一份 SKILL.md）
└── sessions/
    └── <cwd 哈希 16 位十六进制>/
        └── <uuidv7>.jsonl
            （另有 <uuidv7>.jsonl.rewind_points sidecar，不列入会话列表）

# 若存在也会被发现：
<仓库>/.tandrio/skills/
<仓库>/.agents/skills/
~/.agents/skills/
```

`~/.tandrio/`（或 `$TANDRIO_HOME`）以及 git 根到 cwd 路径上的 `AGENTS.md` 会拼进 system prompt（没有 git 根则只看 cwd）。只认文件名 `AGENTS.md`。工具首次访问启动链之外的目录时，若有 git 根且文件未被 gitignore，会注入只含路径的 system reminder，由模型自行决定是否读取。不扫描 `Claude.md` 或其他规则目录。

## 开发

```bash
cargo fmt
cargo test --workspace
```

集成测试在各 crate 的 `tests/`（SSE 夹具、工具行为、持久化、取消、会话界面）。

## 许可证

MIT
