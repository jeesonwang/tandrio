# TUI `/copy`、`/status`、`/model`

日期：2026-09-11  
状态：待审核  
范围：三条斜杠命令与对应 8 行卡片；`config.toml` 的 `[[models]]` 名单；会话内换模型。  
参考：Grok / Codex `/copy` 选历史条、`/status` 只读摘要、`/model` 会话内切换；PI / Codex 的本地 catalog（不打 `{base_url}/v1/models` 填 picker）。  
姊妹 spec：`2026-09-11-tui-transcript-chrome-design.md`（滚动条）、`2026-09-11-tui-session-rename-design.md`、`2026-09-11-tui-file-mentions-design.md`、`2026-09-11-tui-queue-pane-design.md`。  
修订：顶层 `model` 改由 `/settings` 的 Startup model 写入。`/model` 仍只改当前会话、不写文件。见 `2026-09-23-tui-settings-design.md`。  
修订：多家 provider、模型能力、`/effort` 和 `/status` 新增行见 `2026-09-28-providers-and-effort-design.md`。该文取代本文「不做多 provider」这条非目标，以及 §7 里换模型不改端点、缺窗口时沿用上一模型预算的两句。

## 1. 目标与非目标

### 目标

- `/copy` 用 8 行卡挑选已落盘的助手回复，写入现有异步剪贴板。
- `/status` 用 8 行只读卡展示当前会话事实。
- `/model` 从 `~/.nanobuild/config.toml` 的 `[[models]]` 列出可切换模型；选中后从下一轮生效，不写回配置。

### 非目标

- 不把 nanobuild 改成多 `base_url` / 多 provider。
- `/model` 不请求 `{base_url}/models` 来填名单。现有 `model_discovery` 仍只给**已选中模型**补 `context_window` / `max_completion_tokens`。
- 不在 `/status` 里改设置。
- 不复制 User 条、工具输出、Thought（那些仍走拖选 / 块复制）。
- 不把选中模型写成个人配置默认值（没有 PI 式 Ctrl+S 存默认）。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 名单来源 | `config.toml` 的 `[[models]]`，打开 `/model` 时重读 | 对齐 PI 本地 catalog、Codex `model_catalog_json` 的「文件而不是 URL」；编码进已有那份 TOML |
| 缺 `[[models]]` | 名单 = `[当前 model]` | 旧配置能开卡，只是没得切 |
| 切换范围 | 仅当前会话；不写 `config.toml` | 对齐 Grok/Codex 会话内 `/model` |
| 直接切换 | `/model <id>` 不打开卡；id 必须在名单或等于当前模型 | 避免把任意字符串打到下一轮请求 |
| 忙时 | turn / 队列 / compact / rewind 进行中拒绝，toast `busy` | 与 `/mcps reconnect`、`/skills` toggle 同一 busy |
| 快捷键 | 只有 `/model`，**不做 Ctrl+M** | 多数 TTY 把 Ctrl+M 映射成 Enter，会和提交抢键 |

## 3. 共享叠层

输入优先级：permission > delete > rewind > picker > help > mcps > skills > **queue / model / status / copy / rename** > slash > `@` 下拉。

`copy` / `status` / `model` / `rename` / `queue` 互斥。打开其中一张时关掉这一组其它卡以及 slash。它们计入 `modal_overlay_open`：输入失焦、外部点击吞掉、Ctrl+D 不 EOF。Paste 默认吞掉；**rename 输入卡除外**，Paste 写入标题缓冲。

8 行、滚动条、PageUp/Down：见 chrome spec。

Esc 关卡，不武装 rewind。Ctrl+C 关卡并仍发 `CtrlC`。

## 4. 斜杠表

静态 `COMMANDS` 在 `/skills` 与 `/exit` 之间插入。五份第二档 spec 落地后的**终态表序**（`/` 菜单序）：

`/help`、`/always-approve`、`/accept-edits`、`/new`、`/resume`、`/delete`、`/compact`、`/rewind`、`/mcps`、`/skills`、**`/copy`、`/status`、`/model`、`/rename`、`/queue`**、`/exit`。

本 spec 只加入 copy / status / model；rename / queue 由各自 spec 按此序插入。

| command | help | tab | ghost |
| --- | --- | --- | --- |
| `/copy` | `Copy an assistant reply` | `/copy` | ` [last]` |
| `/status` | `Show session status` | `/status` | `` |
| `/model` | `Switch model for this session` | `/model ` | ` [id]` |

`BUILTIN_SLASH_NAMES` 增加 `copy`、`status`、`model`。Skill 光名不能骗过它们。

`/help` 叠层 Commands 段列出本 spec 三条（rename / queue 随其 spec 加入）。没有 `/session`、`/session-info` 别名。不做 Ctrl+M。

## 5. `/copy`

### 5.1 解析

| 输入 | 结果 |
| --- | --- |
| `/copy` | 打开 copy 卡，焦点最新一条助手回复 |
| `/copy last` | 同上（显式默认） |
| `/copy` 其它参数 | `InvalidUsage`，usage：`/copy [last]` |

### 5.2 卡片

标题 `Copy`。每行一条 **Assistant** 的 `content`（trim 后第一行，截断到卡片宽度）。新到旧。空 content 的助手行跳过。没有任何可复制条：toast `no assistant reply to copy`，不打开卡。

↑↓ / `j` `k` / 滚轮 / PageUp/Down 移动。Enter：把该条完整 `content`（不是截断预览）交给现有 clipboard worker。成功 toast 沿用块复制成功文案风格，固定 `Copied assistant reply`（1.5s）；失败 `Clipboard unavailable` 或 `Clipboard timeout`（2s）。关掉卡。

Turn 进行中：列表只含**已经**在 transcript 里的 Assistant 行（含本 turn 已落盘的部分），不打断 turn。

### 5.3 回退

`NullView` / 非 TTY：不打开卡。`/copy` 与 `/copy last` 把最新一条助手 `content` 走同一 clipboard；无条则 system 行 `no assistant reply to copy`。测试假视图可断言 clipboard 调用。

## 6. `/status`

### 6.1 解析

`/status` 无参数打开卡。任何参数 → `InvalidUsage`，usage：`/status`。

### 6.2 卡片

标题 `Status`。只读，↑↓ 仅在超过 8 行时滚动。字段顺序固定，每行 `label  value`（label DIM）：

1. `model` — 当前会话模型 id（可能已与 `config.toml` 的 `model` 不同）
2. `permission` — footer 同一套词：`default` / `always-approve` / `accept-edits`（bypass 优先）
3. `tokens` — `used / window`；尚未有 usage 则 `— / window`。同行括号写 `compact {threshold}%`
4. `session` — 当前 JSONL stem（uuid）
5. `cwd` — 与 header 相同的缩短路径
6. `endpoint` — `base_url` 的 host（`Url` 解析失败则整段 `base_url` 去掉 userinfo）。**禁止**出现 API key、header 值、query 里的密钥

Enter / 可打印键吞掉。Esc 关闭。

### 6.3 回退

不能承载叠层时，把同样六行打成一条或多条 system 消息，不写卡。

## 7. `/model` 与 `[[models]]`

### 7.1 配置

`FileConfig` 增加：

```toml
model = "grok-4"          # 启动默认，也是缺 [[models]] 时的唯一项

[[models]]
id = "grok-4"
name = "Grok 4"           # 可选，卡片旁注
# context_window = 256000
# max_completion_tokens = 8192

[[models]]
id = "grok-3"
name = "Grok 3"
```

`id` 必填、trim 后非空。重复 `id`：后者覆盖前者，打开卡时 toast 一次 `duplicate model id: {id}`。`name` 缺省等于 `id`。`context_window` / `max_completion_tokens` 可选；有则切换时采用并视为用户覆盖（与 CLI/env/toml 顶层覆盖同一档，**不再**对该模型跑 discovery）。

顶层 `model` / `base_url` / `api` / `api_key` 语义不变。启动仍只用顶层 `model`（或 CLI / `NANOBUILD_MODEL`）。`[[models]]` 不参与启动解析，只服务于 `/model`。

### 7.2 打开时重读

每次打开 `/model` 卡（含 Ctrl+M、`/model` 无参数）从 `config_path(home)` 再解析 `model` 与 `[[models]]`。只取这两类键，不重新应用 MCP/skills、不重连。

- 文件缺失：名单 = `[当前会话模型]`，不 toast。
- TOML 坏掉或 `id` 全空：toast `config.toml: {简短错误}`，沿用**启动时或上次成功重读**的名单。
- 成功：替换内存 catalog。

不在会话里 watch 文件；只在打开卡时读。

### 7.3 解析

| 输入 | 结果 |
| --- | --- |
| `/model` | 打开卡（先重读） |
| `/model <id>` | 不打开卡；`id` 在 catalog 或等于当前模型则切换；否则 toast `unknown model` |
| `/model` 多于一个 token | `InvalidUsage`，usage：`/model [id]` |

`<id>` 按字面匹配 catalog 的 `id`（大小写敏感，与 API 模型名一致）。

### 7.4 卡片

标题 `Model`。当前模型一行前缀 `› `（与 slash 选中条同一套选中背景）。有 `name` 且 `name != id` 时：`id` + DIM `name`。

Enter：切换到选中项并关卡。已是当前模型则只关卡，不 toast。

### 7.5 切换

`SessionCommand::SetModel { model, context_window, max_completion_tokens, respond_to }`：把 session 的 `provider_scope.model` 与 sampler `SamplerCommand::UpdateModel` 的 `config.model` / `provider_scope.model` 改成新 id，`provider_id` / `backend` / `base_url` / 鉴权不变。TUI `set_model`，footer 立刻改。`SessionView`：`set_copy_overlay` / `set_status_overlay` / `set_model_overlay`，返回 bool，与 `set_help_overlay` 相同。

- 条目有 `context_window`：`set_context_window` 为该值，视为覆盖。
- 条目有 `max_completion_tokens`：同样覆盖。
- 两者都缺：保持当前会话预算；若 `model_discovery` 开启，sampler 可按**新 id**再发现（失败静默，沿用当前窗口）。

从**下一轮**采样起用新模型。当前 turn 不改。`ProviderScope` 含 model，旧 reasoning / provider state 不会带到新模型。

忙时（`PromptQueueView::busy`、compact、rewind、skills reload）：任何切换路径都 toast `busy`，不改模型。

### 7.6 回退

`NullView`：`/model` 打印 catalog（每行 `id` 与当前标记）；`/model <id>` 在空闲时切换并 system 一行 `model {id}`。

## 8. 测试

- 斜杠：三条进菜单与 `BUILTIN_SLASH_NAMES`；Skill 不能叫 `copy` 光名。
- `/copy last` 与多余参数；无助手条 toast；Enter 调用 clipboard 的完整 content。
- `/status` 六行含 host、不含 key；有参数 InvalidUsage。
- `[[models]]` 缺省 / 重复 id / 坏 TOML toast；打开卡重读看到新条目（测临时 config 文件）。
- `/model grok-3` 空闲切换 footer；busy 不改；未知 id toast。
- 不绑定 Ctrl+M（回归：Ctrl+M 仍是 Enter / 提交，不打开模型卡）。

## 9. README

配置示例补 `[[models]]`。命令表补 `/copy`、`/status`、`/model`。写明 `/model` 只改当前会话、名单来自配置文件而不是模型目录 URL。
