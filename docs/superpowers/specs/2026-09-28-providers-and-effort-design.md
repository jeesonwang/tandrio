# 多 provider、模型能力与 `/effort`

日期：2026-09-28  
状态：待审核  
范围：`config.toml` 可以登记多家 provider；每个模型声明上下文、最大输出、输入模态和思考档；`/model` 与 `/effort` 只改当前会话。  
参考：Pi 的 `models.json` provider、`Model.contextWindow` / `maxTokens` / `input` / `reasoning` / `thinkingLevelMap`，以及 `getSupportedThinkingLevels` 的夹档。Grok `/effort` 的「不支持就不发请求」。nanobuild 现有的三套 API 编码。  
姊妹 spec：`2026-09-11-tui-copy-status-model-design.md`、`2026-09-23-tui-settings-design.md`、`2026-09-24-image-input-design.md`、`2026-08-23-session-tui-design.md`、`2026-09-11-empty-session-discard-design.md`、`2026-09-24-rewind-picker-only-design.md`、`2026-09-18-compaction-strategy-design.md`。  
不抄：Pi 的内置模型目录、OAuth、`/login`、`auth.json`、十几种 `thinkingFormat`、token budget、价格和缓存时长。不按模型改协议或 `base_url`。不按模型改图片缩放。

## 1. 目标与非目标

### 目标

- 一家 provider 自带协议、地址、鉴权和模型表。会话可以在已配置的几家之间切换，下一轮请求打到新的端点。
- 旧的顶层 `api`、`base_url`、`api_key`、`model` 和 `[[models]]` 继续能启动，不必改文件。
- 每个模型可以声明 `context_window`、`max_completion_tokens`、`input`、`reasoning` 和 `thinking_level_map`。
- `/effort` 只列出当前模型映射里有的档，并把映射字符串放进该协议已有的思考字段。
- `/model` 和 `/effort` 都不写 `config.toml`。下次启动仍看文件里的 `provider`、`model` 和模型上的 `thinking_level`。
- 恢复会话时能回到该文件最后一条仍有效的路由。

### 非目标

- 不内置 xAI、Anthropic、OpenAI 或其他厂商目录。没有写进配置的模型不会出现。
- 不做 OAuth、`/login`、`auth.json`，也不从命令输出里读密钥。
- 不让单个模型改写所属 provider 的 `api` 或 `base_url`。同一主机两种协议写成两个 provider。
- 不实现 Pi 的 `thinkingFormat` 分支和 `thinkingBudgets`。三套现有 API 各用自己已经确定的字段。
- 不记录价格，不配置 prompt cache 寿命，不按模型改图片的边长或字节上限。
- `/settings` 不编辑思考档、窗口、输入模态、密钥或端点。
- 不增加 `--provider`。不给 `/effort` 加 Ctrl+S 存默认。
- Skill frontmatter 里的 `effort` 仍忽略。
- 无 TTY 的 `-p` 不打开选择卡，也不新增思考档参数。
- 不改权限、MCP、技能、压缩阈值、主题和 follow-up 的现有配置。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 配置位置 | 仍是 `~/.nanobuild/config.toml` | 不另起 `models.json` |
| 多家的形状 | `[[providers]]` 加嵌套 `[[providers.models]]` | 对应 Pi 的 provider 与其 models |
| 旧文件 | 没有 `[[providers]]` 时合成一家 id 为 `default` 的隐式 provider | 现有配置不用迁移 |
| 思考档词汇 | `off` `minimal` `low` `medium` `high` `xhigh` `max` | 与 Pi 的菜单一致 |
| 谁能选 | 映射表里写成非空字符串的档 | 手写配置不猜测未列出的档 |
| 线上的值 | 映射字符串原样发送 | `minimal = "low"` 表示菜单是 minimal、请求发 low |
| 不支持思考 | `reasoning = false` 时省略思考字段 | 避免 grok-4 这类模型 400 |
| 图片 | 会话里保留；纯文本模型只在请求副本里换成占位句 | 换回支持图片的模型后历史图片还能发 |
| 窗口 | 写在模型上就固定；没写才向该 provider 发现 | 换模型后不用上一家留下的窗口 |
| 启动覆盖 | CLI 与 `NANOBUILD_CONTEXT_WINDOW` / `NANOBUILD_MAX_COMPLETION_TOKENS` 只覆盖启动选中的那个模型 | 之后的 `/model` 用目标模型自己的数 |

## 3. 配置

全局选择和偏好仍在顶层。端点和模型能力进 provider。

```toml
provider = "xai"                 # 可选；启动 provider
model = "grok-4.7"               # 可选；启动模型 id，不含 provider
default_thinking_level = "medium" # 可选；缺省 medium

[[providers]]
id = "xai"                       # 不含 `/` 和空白
api = "chat_completions"         # chat_completions / responses / messages
base_url = "https://api.x.ai/v1"
api_key_env = "XAI_API_KEY"      # 或内联 api_key
# auth_scheme = "bearer"         # 缺省仍按 api 决定
# extra_headers = { "anthropic-version" = "2023-06-01" }
# query_params = { "api-version" = "2024-05-01" }
# env_http_headers = { "x-tenant-token" = "TENANT_TOKEN" }
# model_discovery = true
# models_url = "https://catalog.example/v1/models"
# models_inherit_request_config = false
# include_stream_options = true

[[providers.models]]
id = "grok-4.7"                  # 可以含 `/`
name = "Grok 4.7"                # 可选；缺省等于 id
context_window = 500000          # 可选
max_completion_tokens = 32768    # 可选
input = ["text", "image"]        # 可选
reasoning = true                 # 可选；缺省 false
thinking_level = "high"          # 可选；该模型的启动档

[providers.models.thinking_level_map]
low = "low"
medium = "medium"
high = "high"
xhigh = "xhigh"
```

`text` 永远接受。具名 provider 的模型没写 `input` 时只有 text；写了 `input` 时，列表里有 `image` 才发送图片。隐式 provider 没写 `input` 的默认见第 3.1 节。别的词丢掉并警告 `unknown input: {token}`。

思考档只有这七个键。别的键丢掉并警告 `unknown thinking level: {key}`。值必须是非空字符串；空字符串丢掉该档并警告。没有 TOML null。没写的档就是不提供。

`reasoning = true` 但最终没有任何有效档：跳过该模型，警告 `missing thinking_level_map`。`reasoning = false` 时若写了映射，映射不生效，警告 `thinking_level_map ignored`。`thinking_level` 不在有效档里则忽略并警告，改走全局默认再夹档。

`default_thinking_level` 缺省 `medium`。值不是七档之一时警告并使用 `medium`。

### 3.1 隐式 provider

文件里没有 `[[providers]]` 时，用顶层连接键合成唯一一家，id 固定为 `default`：

- `api`、`base_url`、`api_key`、`auth_scheme`、`extra_headers`、`query_params`、`env_http_headers`
- `model_discovery`、`models_url`、`models_inherit_request_config`、`include_stream_options`
- `[[models]]` 成为它的模型表
- 顶层 `context_window` / `max_completion_tokens` 只作为这家的启动补充，见第 4 节

这家的模型没写 `input` 时，仍按今天的行为发送图片。写了 `input` 就按第 3 节判断。`reasoning` 缺省仍是 false，所以旧模型不会突然带上思考字段。

文件里有 `[[providers]]`，并且顶层还写了任一连接键（`api`、`base_url`、`api_key`、`auth_scheme`、`extra_headers`、`query_params`、`env_http_headers`、`model_discovery`、`models_url`、`models_inherit_request_config`、`include_stream_options`、`[[models]]`、顶层 `context_window`、顶层 `max_completion_tokens`）时，同样合成 `default`，与具名 provider 并列。`provider`、`model` 和 `default_thinking_level` 只是启动选择，不算连接键。因此只写这三项和 `[[providers]]` 时不合成第二家。代码里的内建 `base_url` 也不算用户写了连接键。

`[[providers]]` 的 id 不得为 `default`。撞上则跳过该家并警告 `provider id default is reserved`。

### 3.2 校验

整份 TOML 语法错误：启动失败，沿用今天的 `invalid TOML`。语义问题只丢掉有问题的那一家或那一条，并在启动和每次打开 `/model` 时 toast 警告。

| 条件 | 结果 |
| --- | --- |
| provider id 为空、含 `/` 或空白 | 跳过，警告 |
| 重复的 provider id | 保留先出现的，跳过后出现的，警告 `duplicate provider id: {id}` |
| `api` 不是三种之一，或 `base_url` 不合法 | 跳过该 provider |
| 需要密钥但没有可用的 `api_key` / `api_key_env`；隐式 provider 也没有 `NANOBUILD_API_KEY` | 跳过该 provider |
| `env_http_headers` 指向的变量缺失或为空 | 跳过该 provider 并警告。旧文件只有隐式这一家时，结果仍是启动失败 |
| `auth_scheme = "none"` | 不需要密钥 |
| 模型 id 为空 | 跳过该模型 |
| 同一 provider 内重复模型 id | 后者覆盖前者，警告 `duplicate model id: {provider}/{id}` |

密钥只来自该 provider 的 `api_key`，否则是 `api_key_env` 指向的环境变量。两个都写时用 `api_key`。`NANOBUILD_API_KEY` 只补给隐式 `default`，不进具名 provider。`api_key_env` 未设置或为空，视同没有密钥。任一 provider 内联了 `api_key` 时，文件模式仍是 `0600`。

一家都没有可用模型时，按现有配置错误退出。用户指定了 provider 或模型、但目标不可用时，也退出，不改选另一家。没指定时的落点见第 4 节第 5 步。

## 4. 启动解析

模型令牌的拆分：含 `/` 时，第一个 `/` 之前是 provider id，之后整段是模型 id。不含 `/` 时，在全部有效模型里找这个 id。恰好一个则选中；零个是 `unknown model: {id}`；多个是 `ambiguous model: {id} ({provider/id, ...})`，列出的顺序与配置顺序一致。大小写敏感。

优先级：

1. `--model`
2. `NANOBUILD_MODEL`
3. 顶层 `provider` 与 `model`。只写了 `model` 就按上面的令牌规则解析。只写了 `provider` 就用该家的第一个有效模型。两个都写时，`model` 是这家内部的 id，不再按 `/` 拆。
4. 没有 `[[providers]]` 时，内建 `grok-4` 落在隐式 `default` 上。
5. 有具名 provider、用户又没指定时：隐式 `default` 有效就用它，否则用文件顺序中第一家有效具名 provider 的第一个有效模型。

`--model` 与 `NANOBUILD_MODEL` 使用同一套令牌规则，并覆盖文件里的 `provider` 和 `model`。指定的目标不可用则启动失败，不替换成别的模型。

选中模型的窗口，下面先命中的生效。最大输出用同一顺序：

1. 命令行 `--context-window` / `--max-completion-tokens`
2. `NANOBUILD_CONTEXT_WINDOW` / `NANOBUILD_MAX_COMPLETION_TOKENS`
3. 该模型条目里的字段
4. 仅隐式 provider：顶层同名字段
5. 该 provider 的模型发现
6. 内建 `256000` / `8192`

发现只补这两个数，不补 `input`、`reasoning` 或映射。发现请求使用该 provider 的地址、鉴权、请求头和 query。失败仍静默，并继续往下走。写了第 3 或第 4 步的字段之后，不再为这个字段发发现。

命令行和环境变量的窗口只作用于启动选中的模型。之后 `/model` 换成别的模型时，这两项不再生效。

启动思考档：该模型的 `thinking_level`，否则 `default_thinking_level`，再按第 5.2 节夹进映射。`reasoning = false` 时没有思考档。

## 5. 能力如何跟着模型走

`/model` 成功后，sampler 改到目标 provider 的整份端点：`api`、`base_url`、鉴权、请求头、query、模型发现相关项、`include_stream_options`、模型 id，以及按第 4 节窗口顺序的第 3 到第 6 步算出的窗口和最大输出。命令行和环境变量不参加这次计算。目标是隐式 provider 且模型自己没写窗口时，顶层同名字段仍算第 4 步。`ProviderScope.provider_id` 用配置里的 id，隐式这家就是 `default`。`backend` 与 `model` 同时换成新的。

从下一轮采样起用新端点。当前 turn 不会被改写；忙时根本不切换，见第 8 节。

旧会话里已经写成 `endpoint-…` 的 `provider_id` 不回溯改写。新请求用配置 id。scope 对不上的 opaque reasoning 沿用现在的规则，不放进新 provider 的请求。

### 5.1 输入模态

解析后的输入含 `image` 时，粘贴、`read_file` 和 MCP 图片的发送方式不变，仍以图片输入 spec 为准。隐式模型没写 `input` 时，解析结果含 `image`。解析结果不含 `image` 时走第 7 节。

### 5.2 夹档

固定顺序：`off`，`minimal`，`low`，`medium`，`high`，`xhigh`，`max`。

目标档在当前映射里就用它。否则从该档的位置向后找映射里存在的第一档；后面没有，再向前找最近的一档。例如模型只有 `low` 和 `high` 时，`medium` 变成 `high`，`xhigh` 变成 `high`，`off` 变成 `low`。夹档不 toast。

换到 `reasoning = false` 的模型时，会话思考档清空。换到支持思考的模型时，先取该模型的 `thinking_level`，没有再用 `default_thinking_level`，然后夹档。不沿用上一个模型当时选中的档。

## 6. 请求里的思考字段

会话保存的是菜单档，不是映射字符串。每次组请求时用当前模型的映射现查。

| `api` | 字段 | 有菜单档时 |
| --- | --- | --- |
| `chat_completions` | 顶层 `reasoning_effort` | 映射字符串 |
| `responses` | `reasoning.effort` | 映射字符串 |
| `messages` | `output_config.effort` | 映射字符串 |

`reasoning = false`，或当前没有菜单档时，三个字段都不写。不把 `off` 翻译成省略，也不把 `none` / `minimal` 按协议删掉。用户若要发送 `none`，就在映射里写 `off = "none"`，并且 `/effort off` 选中它。

## 7. 纯文本模型上的图片

会话 JSONL、输入框芯片、队列、steer 和 Ctrl+C 拼回都不改。降级只发生在发给模型的副本上，与现在的 data URL 编码同一处。

- 用户消息里的图片块不编码。连续的图片收成一句 `(image omitted: model does not support images)`。原来的文字留下。整条只有图片时，请求里的文字就是这一句。
- 工具结果的 `images` 不编码，JSONL 里的 `prompt_text` 不改。请求副本的工具文本若因此丢掉了至少一张图，追加一行 `(tool image omitted: model does not support images)`。Chat Completions 不再为这些图合成那条用户消息。
- 被省略的图不占 20 张、16 MiB、24 MiB 和每图 6000 token 的图片预算。占位句只按文字计。
- 同一次请求里只要省略了至少一张，toast 一次 `images omitted for this model`，kind 为 Info。取消在发出之前则不 toast。

换到 `input` 含 `image` 的模型后，历史里的 `ImageRef` 按图片输入 spec 重新发送。

## 8. `/model`

斜杠帮助仍是 `Switch model for this session`。幽灵字改为 ` [provider/id]`。无参数打开卡，先按第 3 节重读文件。带一个令牌则用上次成功读到的名单直接切换，不打开卡。多于一个令牌是 `InvalidUsage`，usage 为 `/model [provider/id]`。

令牌规则与第 4 节相同。`default/grok-4` 在隐式 provider 上始终合法。只有隐式这一家时，裸 id 也合法。

| 结果 | 反馈 |
| --- | --- |
| 找不到 | toast `unknown model` |
| 多家同名 | toast `ambiguous model: {id} ({provider/id, ...})`，不切换 |
| 忙 | toast `busy`，不切换 |
| 已是当前 provider 和模型 | 只关卡，不 toast，不追加路由 |

忙的范围与今天相同：队列忙、压缩进行中、rewind 进行中、skills reload 进行中。

选择卡标题 `Model`。多家 provider 时行文是 `provider/id`；只有隐式一家时行文是裸 id。当前行前缀 `› `。`name` 与 id 不同时，名字用 DIM 放在右侧。Enter 选中并关闭，Esc 关闭。已是当前行则只关闭。

无叠层时，`/model` 逐行打印名单；直接切换成功时 system 一行 `model {标签}`。标签规则与卡片行文相同。

成功切换后 footer 立刻改。只有隐式一家时 footer 模型段仍是裸 id，例如 `grok-4 · default`。有多家时模型段是 `provider/id`，例如 `xai/grok-4.7 · default`。权限词、steer 和 `queued N` 的顺序与颜色不变。

打开卡时的重读失败：toast `config.toml: {错误}`，沿用上次成功的名单。重读成功但当前模型已不在名单里：不改变正在用的端点，toast `current model missing`。

## 9. `/effort`

命令放在 `/model` 与 `/rename` 之间。帮助 `Set reasoning effort for this session`。幽灵字 ` [level]`。`/help` 与斜杠表一起加上它。

无参数：当前模型 `reasoning = false` 时 toast `does not support reasoning`，不打开卡。否则打开标题 `Effort` 的选择卡，只列当前映射里的档，顺序用第 5.2 节的固定顺序。当前档前缀 `› `。Enter 选中，Esc 关闭。

一个参数：ASCII 大小写不敏感，命中后保存规范的小写档名。不在映射里则 toast `unknown effort: {用户输入} ({low, medium, high})`，括号内是该模型实际提供的档，逗号加空格。`reasoning = false` 时同样是 `does not support reasoning`，即使参数看起来像某一档。多于一个参数是 `InvalidUsage`，usage 为 `/effort [level]`。

`/effort` 不看忙。已经发出的请求保持原档，下一轮才用新档。选中当前档只关卡，不 toast，不追加路由。

TUI 成功时不 toast。无叠层时 system 一行 `thinking {level}`；不支持时 system 一行 `does not support reasoning`。

## 10. `/status`、`/settings`

`/status` 在现有行之间插入三行。顺序为：

1. `model`：与 footer 同一套标签
2. `thinking`：当前档；不支持时为 `unsupported`
3. `input`：`text, image` 或 `text`
4. `max output`：当前生效的最大输出 token 数
5. `permission`
6. `follow-up`
7. `tokens`：分子仍是用量；分母是当前模型的上下文窗口
8. `session`
9. `cwd`
10. `endpoint`：当前 provider 的 host，仍不得出现密钥

超过 8 行时卡片照旧滚动。无叠层时按同样顺序打成 system 行。

`/settings` 的 Startup model 候选项与 `/model` 是同一份有效名单。只有隐式一家时，右侧仍显示裸 id，Enter / Space 只写顶层 `model`，不新增 `provider` 键。有多家时，右侧显示 `provider/id`，写入顶层 `provider` 和裸 `model`。文件里的启动值已经不在名单中时，仍把该值插到名单最前，避免一循环就写丢。

这一行不调用会话换模型，不写思考档、窗口或 `input`。下次启动的优先级仍是第 4 节。当前会话模型与这一行无关。

## 11. 会话路由

新增 `ConversationItem::Route`。字段是 `provider`、`model`，以及可选的 `thinking`。不支持思考时省略 `thinking`。它不进入模型上下文，也不算 User 回合。

```json
{"type":"route","provider":"xai","model":"grok-4.7","thinking":"high"}
```

写入时机：

- 新会话文件确定启动路由后写第一条。`/new` 与 `/clear` 沿用进程里已经生效的路由，不重新读启动配置；新文件写这一条。
- `/model` 或 `/effort` 真正改变了 provider、模型或思考档时再追加一条。
- 空会话被放弃时，route 不使文件变成非空。删除条件仍只看有效 User。
- 打开已有文件时，不因为「补一条启动路由」而改写旧文件。

`/resume` 与 `--resume`：

1. 先按第 4 节得到本次进程的启动路由。
2. 文件里没有 route 时，使用启动路由，不 toast。
3. 有 route 时取最后一条。provider 与模型仍在当前配置里则采用它，思考档按当前映射夹好。夹完与文件里的值不同也不回写。
4. 最后一条的 provider 或模型已经不在配置里时，toast `route not in config: {provider}/{model}`，改用启动路由。

`/rewind` 截断时去掉切点之后的 route。截断后的当前路由是剩余的最后一条；一家或模型已经不在配置里则改用本进程启动路由，并使用上面的 toast。sampler 跟着这条路由重绑。没有剩余 route 的旧文件使用本进程启动路由。rewind 本身不追加 route。

全量压缩后的新记录保留压缩前的最后一条 route，放在摘要之后。`/resume` 仍取文件中的最后一条。

## 12. 测试

- 没有 `[[providers]]` 的旧文件仍能启动，footer 是裸模型 id，请求不带思考字段，图片仍发送。
- 只有 `[[providers]]` 加顶层 `provider` / `model` 时不合成 `default`。顶层 `base_url` 或 `[[models]]` 与 `[[providers]]` 并存时出现 `default`。未指定启动目标时，有效的隐式 provider 优先于具名 provider。id 为 `default` 的具名 provider 被跳过。
- `NANOBUILD_API_KEY` 不进入具名 provider。缺密钥的具名 provider 被跳过；用户点名了它则启动失败。
- `--model xai/grok-4.7` 选中该对。裸 id 唯一时选中，重复时失败且错误里列出全部 `provider/id`。
- 模型条目上的窗口压过发现。没写的字段才会发现。换模型后不保留上一模型的窗口，也不再使用启动时的命令行窗口。
- `reasoning = true` 且没有有效映射的模型被跳过。`/effort` 在 `reasoning = false` 时不打开卡。
- `/effort high` 写出对应协议的字段，值等于映射字符串。`minimal = "low"` 时请求里是 `low`。不支持的档 toast 含实际名单。
- 纯文本模型的请求副本没有图片块，JSONL 仍保留 `ImageRef`，并 toast 一次。换回支持图片的模型后同一张图会再次发送。
- `/model` 在队列忙、压缩、rewind、skills reload 时不切换。`/effort` 在 turn 进行中仍改变下一轮的档。
- Startup model 在多家时写 `provider` 与 `model`，不改变当前会话。只有隐式一家时不写 `provider`。
- 新会话有一条 route。`/resume` 恢复最后一条。目标已删除时回到启动路由并 toast。无 route 的旧文件不改写，使用启动路由。
- rewind 去掉切点之后的 route，并把 sampler 绑回剩余的最后一条。压缩结果仍能读到最后一条 route。
- 只有 route、没有有效 User 的新文件，在退出时仍按空会话删除。

## 13. README

中英文 README 的配置示例补 `[[providers]]`、模型能力字段和 `/effort`。写明旧的顶层连接键仍表示隐式这一家，`/model` 与 `/effort` 不写文件，名单不来自模型目录 URL。
