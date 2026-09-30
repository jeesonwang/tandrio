# TUI MCP / Skills 叠层与斜杠命令

日期：2026-09-11  
状态：已实现；展示形态被后续规格取代  
范围：交互 TUI 中 `/mcps`、`/skills` 的展示与操作；斜杠命令命名；Skill 启用状态从叠层写回个人配置。  
参考：Grok Build `/mcps` / `/skills` 扩展弹层（查看、刷新、Space 开关）；Codex `/mcp` 色标清单与 `/skills` 开关菜单。实现落在 nanobuild 已有的 `/resume` / `/rewind` 卡片叠层上，不移植 Grok pager 扩展 modal。  
取代：`2026-09-08-mcp-skills-design.md` 中 M4 的 `/mcp` 列表展示、S4 的 `/skills` / `/skill` 斜杠表面，以及 README 里对应命令表。MCP 连接、Skill 发现/加载、busy、权限语义不改。  
修订：2026-09-14，`/mcps` `/skills` 的**展示形态**改为居中浮窗（搜索栏 + 分组折叠），见 `2026-09-14-tui-modal-window-design.md`。本文 §3 斜杠解析、§3.4 调用预检、§5 Space 写盘、busy、回退表格、InputEvent 仍然有效；§4 底卡布局、标题里塞快捷键、字母键全部吞掉，以新规格为准。2026-09-15：浮窗 Skills 行不再画 `user/model` 资格徽章；开着无徽章，关掉画 `[disabled]`。本文 §4.2 徽章表只描述旧底卡，TUI 以 modal-window spec §5.3 为准。2026-09-30：展开的 Skill 标题行不再留截断 description，诊断标题不再留 message，见 modal-window spec §5.3。Help 展开同样去掉标题上的说明。同日：Skills 浮窗选中叶子按 Enter 不再调用，组头 Enter 仍折叠；本文 §4.2 的叠层 Enter 以 modal-window spec 为准。`/skills <name>` 与 `/<name>` 仍可调用。

## 1. 目标与非目标

### 目标

- `/mcp` 与 `/skills` 不再把整段描述、绝对路径、`{:?}` 诊断 dump 进 transcript 系统消息。
- 命令名对齐 Grok：MCP 入口是 **`/mcps`**；Skills 只保留 **`/skills`**。删除 `/skill`。
- 交互 TUI 用卡片叠层查看 MCP 服务器与 Skill 目录；可重连、重扫、调用、开关 Skill。
- Space 开关 Skill，持久化到个人 `config.toml` 的 `[skills].disabled`，当前会话立刻生效。
- 用户可调用的 Skill 出现在 `/` 菜单；内置命令永远赢光名。
- 不能承载叠层的视图（`NullView`、测试假视图）打印同一套多行表格，不丢信息。

### 非目标

- Grok 式多 tab 扩展中心、插件/marketplace、从 TUI 增删 MCP 服务器、OAuth / auth、持久化 MCP `enabled`。
- 改 `user-invocable` / `disable-model-invocation` frontmatter，或 `[skills].enabled` 总开关。
- 会话级、不写盘的开关（重启丢失）。
- Skill 文件监听、qualified 名（`/user:review`）、`$` mention。
- 给 `/help` 换皮。
- 改 MCP 初始化、reconnect actor、Skill 发现顺序、权限、compact。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 形态 | `/resume` 同款卡片叠层，不写 transcript | nanobuild 已有 picker；Grok 全量 modal 超出本仓库范围 |
| MCP 命令 | `/mcps` 正名；`/mcp` 隐藏别名，不进 `/` 菜单与 `/help` | 用户明确要求 `/mcps`；旧输入不断 |
| Skills 命令 | 只留 `/skills`；删除 `/skill` | 浏览/调用/开关一条入口；Grok/Codex 都没有 `/skill` |
| 调用 | `/skills <name> [args]` 与 `/<name> [args]` | 撞名走前者；光名给内置 |
| 子命令保留字 | `/skills` 仅 `reload`；`/mcps` 仅 `reconnect` | 名叫 `reload` 的 Skill 用 `/reload` 调 |
| Skill 开关 | 叠层 Space；写 `[skills].disabled`；内存立刻打标 | Grok `x.ai/skills/toggle` 同语义；这是本轮唯一的「配置」 |
| MCP 配置 | 仍改 toml；叠层只看状态 + 重连 + 展开工具名 | 开关 MCP 要动进程生命周期，另开阶段 |
| 开关时机 | turn / 队列 / compact / rewind / skills reload 进行中拒绝，先不写盘 | 避免采样中途改 `load_skill`。MCP in-flight 不挡住 toggle |
| 持久化顺序 | 先写个人配置，再打内存 catalog | 崩溃后以磁盘为准；写失败则不改会话 |
| 斜杠菜单 | 静态内置 + 当前 catalog 中 `enabled && user_invocable` 的 Skill | 对齐 Grok「Skill 就是斜杠命令」 |
| 文本回退 | `SessionView` 若不能承载叠层，则 `system` 打印同一表格 | 测试与无 TTY 假视图仍可断言 |
| 列表行 | 一条 Skill / 一台 MCP / 一条诊断 = 卡片一行（描述做同行 DIM 详情） | 现有 picker 按 `entries.len()` 分配高度；多行条目会把选中下标和滚动算乱 |
| 撞名集合 | `parse_input` 认出的全部内置名与别名，不只是 `/` 菜单静态表 | `/clear`、`/mcp` 不在菜单里，但解析优先；Skill 光名不能骗过它们 |
| 操作回执 | 叠层内的 reconnect/reload/toggle 用 toast + 就地刷新，不把目录再 dump 进 transcript | 今日 `/skills reload` 成功后会再打一整份列表，不改等于白做 |
| toggle busy | turn / 队列 / compact / rewind / 进行中的 skills reload | MCP initialize/reconnect 只改 MCP 工具表；`ToolBridge` 有 `RwLock`，不必因此挡住 Space |

## 3. 斜杠命令

### 3.1 解析

| 输入 | 结果 |
| --- | --- |
| `/mcps`、`/mcp` | 打开 MCP 叠层（TUI）或打印 MCP 表格（回退） |
| `/mcps reconnect <server>`、`/mcp reconnect <server>` | 空闲时重连该服务器；busy 时错误 `busy`，不打开叠层 |
| `/mcps` / `/mcp` 其它参数（含 `/mcps reconnect` 缺 server） | `InvalidUsage`，usage 一律 `/mcps [reconnect <server>]`（别名也不改口成 `/mcp`） |
| `/skills` | 打开 Skills 叠层或打印 Skills 表格 |
| `/skills reload` | 空闲时重扫；busy 时错误 `busy` |
| `/skills <name> [args]` | 调用该 Skill（`name` 不是 `reload`） |
| `/skills reload` 另带 token | `InvalidUsage`，usage：`/skills [reload | <name> [args]]` |
| `/<name> [args]` | 内置未命中后：catalog 有该名则走 3.4 预检；catalog 无该名则 `unknown command: /<name>…` |
| `/skill`、`/skill ...` | **不**当成名叫 `skill` 的 Skill。固定提示：`unknown command: /skill; use /skills <name> [args] or /<name>` |
| `/help` | 仍列内置命令（含 `/mcps`、`/skills`，不含 `/mcp`、`/skill`）。不列动态 Skill |

`/skills <name> [args]` 的 `args` 保留 name 后的原始空白与引号，规则与今日 `/skill` 相同。

打字调用与叠层 Enter 走同一预检（见 3.4）。内置光名永远优先。

### 3.2 `/` 菜单

静态表删除 `/mcp`、`/skill`，加入：

- `/mcps` — `List MCP servers or reconnect one`，Tab 填 `/mcps`
- `/skills` — `List skills, reload, or invoke one`，Tab 填 `/skills`

其后追加当前会话 catalog 里 `enabled && user_invocable`、且光名不在 **解析撞名集合** 中的 Skill，按 name 字典序：

- `command`：`/<name>`
- `help`：截断后的 description（与叠层同行详情同一预算）
- `tab`：若 `argument_hint` 有值则为 `/<name> `（尾空格），否则 `/<name>`

解析撞名集合（光名，不含 `/`）是 `parse_input` 会当成内置/别名的全部 token，**不是** `/` 菜单静态表。至少包括：

`help`、`exit`、`always-approve`、`accept-edits`、`new`、`clear`、`delete`、`compact`、`rewind`、`resume`、`mcp`、`mcps`、`skills`、`skill`

因此：名叫 `clear` 的 Skill 不能出现成 `/clear`（那会跑 `/new` 别名）；名叫 `mcp` / `mcps` / `skill` 的同理。它们只能 `/skills <name>`。名叫 `skill` 的 Skill 连 `/skill` 也不能用（迁移提示优先）。

`slash_matches` 改为「静态内置 + 动态 Skill 行」。`slash_matches("/").len()` 随 catalog 变化，静态个数断言改成「含全部内置、不含 `/mcp` `/skill`」。

catalog 更新（reload、toggle、会话开始、resume 换会话）后立刻刷新菜单。disabled 或不可用户调用的 Skill 不出现。

前缀匹配保持现有 `starts_with`；`/rev` 可同时命中 `/rewind` 与 Skill `/review`。

### 3.3 删除的命令

`SlashCommand::SkillInvoke` 仍可表示「调用 Skill」的解析结果，但触发源只有 `/skills <name>` 与 `/<name>`，不再有 `/skill`。

### 3.4 调用预检

`session_ui` 在 `submit_skill_turn` 之前查当前 `skills_cache`：

| catalog 状态 | 行为 |
| --- | --- |
| `enabled && user_invocable` | 提交 turn（与今日相同） |
| 存在但 `!enabled` | 不提交、不 echo 用户 Skill 条；错误 `skill is disabled` |
| 存在但 `!user_invocable` | 同上，错误 `skill is not user-invocable` |
| 不存在 | 同上，错误 `unknown skill: <name>` |

TUI 叠层用 toast；回退视图用 `system` Error。打字 `/skills nosuch` 与叠层 Enter 同一套文案，避免「叠层 toast、打字却开一次失败 turn」。

## 4. 叠层交互

叠层复用 session picker 卡片：标题、可滚动行、选中标记 `›`、Esc 关闭。打开时清空已提交的 composer（斜杠行已被消费）。同一时刻只允许一张操作叠层。优先级：权限卡 > delete > rewind > session picker > **mcps/skills** > slash 推荐。mcps 与 skills 互斥，后打开的取代先打开的。

**一条可选中项 = 卡片一行。** `allocate_screen` 的 `slash_rows` 用可选中项数量（MCP 展开时再加上展开出来的工具行，那些行不可选）。选中下标是项下标，不是屏幕行号。MCP 展开的工具行紧跟在所属服务器下面，↑/↓ 跳过它们。

键盘与 `/resume` 一致：↑/↓、滚轮移动选择；Esc 关闭且不向 session 发事件。未绑定键（含 Space 在 MCP 叠层上、字母、粘贴）全部吞掉，不进 composer、不滚 transcript。Ctrl-C 仍由全局处理（取消 turn），不另订「先关叠层」协议。本轮不新增独立鼠标协议。

`/new`、`/clear`、`/resume` 换会话、`/delete` 确认、rewind 确认成功后必须 `set_mcps_overlay(None)` 且 `set_skills_overlay(None)`。权限卡出现时不画这两张卡（现有互斥已经挡住输入）。

打开叠层不发起 MCP 连接、不重扫 Skill。数据来自当前缓存快照。缓存因扩展事件变化、reconnect/reload 完成、toggle 完成时，若叠层开着：按 **name** 保住选中项与 MCP 展开集，就地刷新行；name 已消失则选中钳到最近合法行。

路径展示：先相对会话 cwd（例 `.nanobuild/skills`），否则用与顶栏相同的 `shorten_cwd`（`$HOME` → `~`）。home 取 `dirs::home_dir()`，与 `set_header` 一致。

### 4.1 `/mcps`

标题：`MCP servers · ↑/↓ · Enter tools · r reconnect · Esc`。窄于标题时按卡片现有截断。

无服务器（快捷键只在标题，不在正文重复）：

```text
 MCP servers · ↑/↓ · Enter tools · r reconnect · Esc
  No MCP servers configured
  Add [mcp_servers.<name>] in ~/.nanobuild/config.toml
```

占位行不可重连、不可展开。Enter / `r` 为 no-op。

有服务器，一行一台，含配置了但 Disabled 的：

```text
 MCP servers · 3 configured
 › docs          ready           4 tools
   github        auth required   0 tools   missing bearer
   broken        failed          0 tools   must set command or url
```

列：name（左、`BRANCH`）、status、`{n} tools`、剩余宽度给脱敏 `last_error`（不够就截断加 `…`）。status 文案与 `crates/nanobuild/src/tui/theme.rs` 色：

| 状态 | 文案 | 色 |
| --- | --- | --- |
| Ready | `ready` | `ACCENT_SUCCESS` |
| Connecting | `connecting` | `RUNNING` |
| AuthRequired | `auth required` | `WRITING` |
| Failed | `failed` | `FAILED` |
| Disabled | `disabled` | `DIM` |
| Stopped | `stopped` | `DIM` |

`Enter` 切换选中服务器的工具名展开。展开行缩进列在该服务器下方，列出当前 registry 里该 server 的 **原始 tool 名**（不是 `server__tool`），字典序；无工具则一行 `no tools`。展开行不可独立选中，↑/↓ 仍在服务器之间移动。工具名来自打开/刷新时的快照，查询本身不连接。

`r`：对选中服务器提交现有 `submit_mcp_reconnect`。busy（turn / 队列 / compact / rewind / `extension_snapshot().in_flight` / 已有 `mcp_rx`）则 toast `busy`，叠层不关。空列表按 `r` 为 no-op。

回执：

- 叠层开着：开始 toast `reconnecting <server>`；完成 toast `mcp reconnect completed` 或错误摘要；刷新叠层。**不要**再 `system` 打「reconnecting…」/「mcp reconnect completed」，也不 dump 目录。
- 回退视图：保持今日 `system` 行（`reconnecting <server>` 与完成/失败），仍不 dump 目录。

不提供 Space 开关 MCP、不写 `[mcp_servers.<name>].enabled`。MCP 叠层上的 Space 吞掉。

### 4.2 `/skills`

标题：`Skills · ↑/↓ · Enter run · Space toggle · r reload · Esc`。

有 Skill（一行一项，描述做同行 DIM 详情，对齐 `/resume` 的 title+detail）：

```text
 Skills · 1 ready · 1 diagnostic · ↑/↓ · Enter run · Space toggle · r reload · Esc
 › codebase-memory  user/model  ~/.agents/skills  Use the codebase knowledge graph…
   review           disabled    .nanobuild/skills  Review the current diff.
   presentations    invalid name  invalid skill name 'Presentations'
```

规则：

- Skill 行：`name` + 资格徽章 + 短来源（扫描根 `SkillInfo.source`）+ 截断 description。`inner_width < 40`：只画 name + 徽章。否则来源与描述争剩余宽度，描述截到 `min(60, 剩余)`，超出加 `…`。
- 徽章（旧底卡）：`enabled && user_invocable` → `user`；`enabled && !disable_model_invocation` → `model`；两者都有 → `user/model`；`!enabled` → `disabled`（不再写 `user/model`）；enabled 但两入口都关 → `none`。居中浮窗覆盖：开着不画徽章；关掉为独立 span `[disabled]`（`ACCENT_ERROR`），见 modal-window spec §5.3。
- `N ready` 计 `enabled == true` 的条数；disabled 仍列出。无诊断时标题省略 `· {d} diagnostic`。
- 诊断是同一列表里的可选中行，排在全部 Skill 之后，**不**再单独画 `Diagnostics` 分区标题（避免不可选项把选中下标弄乱）。Enter / Space 为 no-op（不 toast）。kind 用小写短语，禁止 `{:?}`：

| `SkillDiagnosticKind` | 文案 |
| --- | --- |
| InvalidMetadata | `invalid metadata` |
| InvalidName | `invalid name` |
| Overridden | `overridden` |
| Conflict | `conflict` |
| Ignored | `ignored` |
| UnknownField | `unknown field` |
| UnsupportedExecution | `unsupported field` |
| OutsideRoot | `outside root` |
| Io | `io error` |
| Limit | `limit` |
| NotUtf8 | `not utf-8` |

诊断行：父目录名（取不到则省略）+ kind 文案 + 截断 `message`（与 kind 重复则不再写一遍）+ 短路径做 DIM 详情。

无 Skill 且无诊断：

```text
 Skills · ↑/↓ · Enter run · Space toggle · r reload · Esc
  No skills found
  Place SKILL.md under .nanobuild/skills, .agents/skills, or ~/.nanobuild/skills
```

`Enter`：选中 Skill 则走 3.4 预检；通过则关闭叠层并 `Line("/skills <name>")`（无 args）。失败 toast，叠层保持。诊断行 / 空列表 Enter 为 no-op。

`r`：提交现有 `submit_skills_reload`。busy（turn / 队列 / compact / rewind / `extension_snapshot().in_flight` / 已有 `skills_rx`）则 toast `busy`。

回执：

- 叠层开着：完成 toast `skills reloaded` 或错误摘要，就地刷新。**禁止**再循环 `format_skills_status` 写入 transcript（今日 reload 成功会 dump 整份目录，必须去掉）。
- 回退视图：`system` `skills reloaded`，然后打印回退表格（这是回退视图看见目录的方式）。

`Space`：见第 5 节。诊断行、空列表为 no-op。

### 4.3 回退表格

`set_mcps_overlay` / `set_skills_overlay` 返回是否由视图承接。`false` 时 `session_ui` 把同一数据集格式化成多行 `system` Info，不再出现今日这种单行拼接。要求：

- 多行、截断描述、短路径、小写 kind；诊断可另起 `Diagnostics` 小标题（回退表格不是 picker，分区标题无妨）。
- 空态文案与叠层相同。
- 不把 `Triggers on:` 整段铺满。

TUI 承接叠层时 **禁止** 再写这些表格进 transcript。

## 5. Skill enable / disable

这是本轮唯一写入配置的操作。语义与发现层已有契约一致：`[skills].disabled` 按 **name** 把胜者标成 `enabled = false`；条目仍在目录；用户斜杠与 `load_skill` 都拒绝；ignore 才会从目录消失。不改 frontmatter，不改 `[skills].enabled`。

### 5.1 交互

选中一条 Skill，Space：

- 当前 `enabled` → 把 name 写入 `disabled`（已在则幂等）。
- 当前 `!enabled` → 从 `disabled` 去掉该 name。

叠层不关。徽章、`/` 菜单、`load_skill` 是否注册立刻变。成功不写 transcript；失败 toast 原因。

### 5.2 busy

在写盘之前检查：`session_busy`（turn / 队列 / compact / rewind）或已有 `skills_rx`（reload 进行中）。busy 则 toast `busy`，不写盘、不改 catalog。

MCP `in_flight`（initialize / reconnect）**不**挡住 toggle：只改 `SkillsConfig` 与 skill loader，与 MCP 工具注册不是同一把长时间锁。reload 仍受 MCP in-flight 挡住，与今日 `/skills reload` 一致。

### 5.3 写盘

只改 **个人** 配置。路径必须是启动 `run()` 时读过的那一份：`config_path(home)` → `{home}/.nanobuild/config.toml`（通常即 `~/.nanobuild/config.toml`）。把该 `PathBuf` 经 `SessionUiOptions`（或等价参数）传入 `session_ui`，测试传入临时文件。禁止在 toggle 时再猜 `dirs::home_dir()`。`NANOBUILD_HOME` 只影响 Skill 扫描根，不改配置文件路径。不改仓库内文件。无 `home`、因而启动时就没读过配置文件的进程：Space toast `no user config path`，不写盘。

用 `toml_edit` 保留注释与无关键：

1. 文件不存在：创建父目录，写入仅含 `[skills]` 与 `disabled` 的新文件。
2. 文件存在但不是合法 TOML：失败，toast，会话不变。
3. 无 `[skills]`：在文件末尾追加该表。
4. 只动 `skills.disabled` 数组（按 name 增删）。不重写 `paths` / `ignore` / `enabled`，不排序其它表。
5. 若已有 `disabled` 但不是 TOML 数组：失败 toast，文件与会话都不变。
6. 数组空时保留 `disabled = []`，不删除 `[skills]` 表。
7. 经现有 `write_config_atomic` 落盘；若文件含 `api_key` 则仍是 Unix `0600`。

禁止把整份配置 serde 再写回去（会丢掉注释）。

### 5.4 会话生效

写盘成功后再向 actor 发 `SetSkillEnabled { name, enabled }`（名称可更贴实现，契约如下）：

- 更新内存 `SkillsConfig.disabled`。
- **不** 全盘重扫。只给 catalog 里该 name 的 `SkillInfo.enabled` 赋值；name 不在 catalog 则成功 no-op（磁盘仍已更新）。
- 调用现有 `publish_skills`：没有模型可调用条目时卸掉 `load_skill`，有则挂上同一 catalog Arc。
- 发布扩展状态，使 `skills_cache` 与开着的叠层、斜杠菜单刷新。

不读 SKILL.md、不改 hash/path/source。下一次 `/skills reload` 仍按磁盘配置全量发现，与这次开关一致。

若写盘成功而 actor 因竞态返回 busy：toast `saved to config; press r to apply`。不回滚文件。不在采样过程中强行改工具表。

写盘失败：不发 actor 命令，toast 错误（IO 摘要，不含文件里的密钥）。

### 5.5 资格后果

| 变化 | `/<name>` 与 `/` 菜单 | `/skills <name>` 与叠层 Enter | 模型 `load_skill` |
| --- | --- | --- | --- |
| disable | 立即消失 / 拒绝 | toast `skill is disabled` | 拒绝，catalog 仍列该项 |
| enable 且 `user_invocable` | 立即可用 | 可调用 | 若未 `disable_model_invocation` 则可调用 |
| enable 但 `!user_invocable` | 不出现 | toast `skill is not user-invocable` | 由 frontmatter 决定 |

## 6. 数据与模块边界

```text
parse_input          命令名与子命令
slash.rs             静态内置 + 动态 Skill 行
session_ui           打开/刷新叠层；写 config；提交 reconnect/reload/toggle/invoke
TuiView              画卡片、键盘、把 r/Space/Enter 变成 InputEvent
extensions_ui        纯函数：行布局、截断、诊断文案、回退表格
nanobuild-shell      SetSkillEnabled + 现有 reconnect/reload/publish_skills
config.rs            toml_edit 只改 skills.disabled；原子写回
```

`SessionView` 增补：

```rust
fn set_mcps_overlay(&mut self, overlay: Option<McpsOverlay>) -> bool;
fn set_skills_overlay(&mut self, overlay: Option<SkillsOverlay>) -> bool;
fn set_skill_slash_entries(&mut self, entries: &[SkillSlashEntry]);
```

默认实现返回 `false` / 忽略，供 `NullView`。`TuiView` 返回 `true`。`session_ui_tests` / `extensions_e2e_tests` 的 Recording/Capture 视图保持 `false`，用回退表格断言；叠层键盘与绘制只在 `TuiView` 单测。

`McpsOverlay` 持有服务器行（name、status、tool_count、last_error、tools）、`selected`、展开集合。`SkillsOverlay` 持有 Skill 行、诊断、`selected`。工具名在 CLI 从当前 MCP registry 快照按 server 聚合，不新增网络调用。

`InputEvent` 增补（名称可调整，语义固定）：

- `McpsReconnect { server: String }`
- `SkillsReload`
- `SkillsToggle { name: String }`
- 调用仍可走 `Line("/skills <name>")`，避免两条 invoke 路径。

Esc 关叠层只发生在 `TuiView`，不发 `InputEvent`。

`toml_edit` 加到 workspace 依赖，仅 `nanobuild` crate 用来改个人配置。

## 7. 错误与空态

| 情境 | 行为 |
| --- | --- |
| 无 MCP 配置 | 叠层空态；不说「未配置」却藏编辑路径 |
| MCP Connecting | 显示 `connecting`，查询不连接 |
| reconnect / reload / toggle 时 busy | toast `busy`，叠层保持 |
| 不可调用 / 已禁用时 Enter | 对应 toast，叠层保持 |
| 配置不是 TOML / 写失败 | toast，catalog 不变 |
| 写成功、apply busy | toast `saved to config; press r to apply` |
| `/skill` | 迁移提示，绝不调用名为 `skill` 的 Skill |
| 名叫 `reload` 的 Skill | `/skills reload` 仍重扫；调用用 `/reload` |

toast 沿用现有 2s 机制。成功开关不 toast。

## 8. 测试

不把 PTY 手测当合并门槛。至少覆盖：

**解析**

- `/mcps`、`/mcp`、`/mcps reconnect docs`、多余 token → InvalidUsage（usage 字符串含 `/mcps`）
- `/skills`、`/skills reload`、`/skills review`、`/skills review a  "b c"` 保留空白
- `/skills reload extra` → InvalidUsage
- `/skills nosuch` 预检为 `unknown skill`，不 `echo_skill_user`
- `/skill`、`/skill review` → 迁移提示，不是 `SkillInvoke { name: "skill" }`
- `/help` 仍是 Help；Skill `help` 只能 `/skills help`

**格式化**

- 空 MCP / 空 Skill 文案
- ready / failed / disabled 行；错误截断
- 长 description 截到 60 宽并带 `…`；一行一项
- 诊断 `InvalidName` 输出 `invalid name` 而不是 `InvalidName`
- 来源在 cwd 下 → 相对路径；`/Users/me/.agents/skills` + home → `~/.agents/skills`

**叠层（TuiView 快照，对齐 session picker 测试）**

- `/mcps` 打开卡片，Esc 关闭且无 `InputEvent`
- ↑/↓ 选中；`r` 发出 reconnect；空列表 `r` 无事件
- Enter 展开/折叠工具名
- `/skills` 打开；Enter 对可调用 Skill 关叠层并发出调用
- Space 发出 toggle 事件；session_ui 在 turn busy 时 toast 且不写盘；MCP initialize 期间仍发出
- MCP 叠层 Space 不发 toggle、不进 composer
- 权限/rewind 开着时不画 mcps 卡（沿用现有互斥）
- `/new` 后叠层关闭

**toggle 与配置**

- 无文件：创建 `[skills] disabled = ["review"]`
- 已有注释的 `[skills]`：注释与其它键仍在，只改 `disabled`
- enable 后 `disabled = []` 仍在
- 非法 TOML：文件不变
- 含 `api_key` 时 Unix 模式 0600
- actor：disable 后 `user_invocable` 查询失败、`expose_load_skill` 随最后一条模型条目卸掉；enable 恢复；不存在的 name no-op

**斜杠菜单**

- 可调用 Skill 出现；disable 后消失
- 与 `/help`、`/clear`、`/mcp` 撞名的 Skill 不进 `/` 菜单光名
- 静态表无 `/mcp`、`/skill`

**session_ui**

- TUI 承接叠层时 transcript 无目录 dump；reload 成功也不再 dump
- 回退视图收到多行表格
- reload/reconnect 在叠层内用 toast；回退视图仍 `system` 完成行

## 9. 文档

`README.md` 与 `README.zh-CN.md` 同步：

- 命令表：`/mcps`、`/mcps reconnect`、`/skills`、`/skills reload`、`/skills <name> [args]`、`/<name>`
- 删除 `/mcp` 作为公开命令、删除 `/skill`
- 注明 `/mcp` 为隐藏别名
- Skills 节写明叠层 Space 写 `[skills].disabled`，`r` 重扫

## 10. 验收清单

| ID | 情境 |
| --- | --- |
| A1 | TUI 输入 `/mcps` / `/skills` 打开叠层，transcript 无目录 dump；`/skills reload` 成功后同样不 dump |
| A2 | `/mcp` 仍打开 MCP 叠层，但不出现在 `/` 与 `/help` |
| A3 | `/skill` 提示新用法，不调用 Skill |
| A4 | `/skills review …` 与 `/review …` 调用；`/help` 不被 Skill 抢走 |
| A5 | `/` 菜单含用户可调用 Skill；disable 后消失 |
| A6 | MCP 行含状态色、工具数、截断错误；Enter 展开工具名；`r` 重连 |
| A7 | Skill 行含截断描述、短路径、徽章；诊断行无 `{:?}` |
| A8 | Space disable/enable 写启动时那份个人配置且当前会话资格立刻变；turn busy 时不写盘；MCP initialize 不挡 Space |
| A9 | 写配置保留注释；失败不改会话 |
| A10 | 回退视图打印多行表格；40/80/120 列截断有单测 |
| A11 | reconnect/reload 的 actor busy 与进程语义保持 `2026-09-08-mcp-skills-design.md` |

未验证（与既有 MCP spec 相同，本轮不新增）：真实 MCP 登录、OAuth、手工窄终端观感。
