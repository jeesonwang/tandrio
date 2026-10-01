# `/settings`

日期：2026-09-23  
状态：待审核  
范围：交互 TUI 的 `/settings` 浮窗，以及下面六项偏好。写盘沿用 `~/.nanobuild/config.toml` 的局部更新。  
参考：浮窗 chrome 用 `2026-09-14-tui-modal-window-design.md` 的 Help 那一档（居中 `large()`、搜索、可折叠分组）。Grok 的设置目录有大约四十项；本文只收已经有运行时效果的这几行，不搬那份目录。  
姊妹 spec：`2026-08-23-session-tui-design.md`（斜杠集合）、`2026-09-14-tui-modal-window-design.md`（浮窗）、`2026-09-11-tui-copy-status-model-design.md`（`/model` 仍不写文件）、`2026-09-19-follow-up-queue-steer-design.md`（queue / steer）、`2026-09-08-tui-activity-group-design.md`（Run / Edit 内建默认展开）、`2026-09-09-compaction-full-replace-design.md` 与 `2026-09-18-compaction-strategy-design.md`（自动压缩闸门；百分比默认仍是 85）、`2026-09-21-tui-footer-permission-color-design.md`（权限词颜色，两个主题都不变）。  
修订：非字符串 `theme` 也落入默认值。`/new` 与 `/resume` 继承本进程当前压缩百分比。`StreamingTail` 前景在两个主题里保持现有混色。色板收到 `Palette`。`terminal` 仍只改清屏底、助手正文、扫光和菱形的混合底，以及流式光标底，不另备一套色值。见 `2026-09-26-tui-theme-palette.md`。  
修订：不是隐式一家时，Startup model 右侧显示 `id [provider]`，写入 `provider` 与 `model`。只有隐式一家时仍只写顶层 `model`。见 `2026-09-28-providers-and-effort-design.md`。

## 1. 目标与非目标

### 目标

- `/settings` 打开一张与 `/help` 同类的居中浮窗。六个偏好按组列出，当前值在行右侧。
- Enter 或 Space 在该行的候选项里循环，并立刻按第 5 节生效。
- 需要记住的项用 `toml_edit` 改对应键，保留文件里的其他键；含 `api_key` 时文件模式仍是 `0600`。
- `/steer`、`/queue`、`/accept-edits`、`/always-approve`、Shift+Tab、`/model` 保留。权限模式和 follow-up 与这些入口是同一份状态。

### 非目标

- 密钥、请求头、`base_url`、`api`、模型发现、`context_window`、`max_completion_tokens`、权限规则、工作区边界、MCP 服务器定义、技能目录和单个技能开关。
- `/status`、`/skills`、`/mcps`、`/new`、`/rename`、`/compact`、`/rewind`、`/delete`、`/exit` 的现有职责。
- 把权限模式写成下次启动的默认值。`always-approve` 仍只活在当前进程，启动时只看 `--always-approve` / `--accept-edits`，否则是 `default`。
- 用 `/settings` 切换当前会话模型。
- 浅色主题、Tokyo Night 界面色、Rose Pine，以及让代码高亮跟着主题走。
- 改 Write、Read、List、Search、Thought、活动组、`get_task_output`、`kill_task` 的默认开合。
- 把已经在滚动区里的 Run / Edit 按新设置重折或重开。
- 给 `/settings` 绑全局快捷键。
- 无 TTY 的 `-p` 打开浮窗。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 形态 | Help 同款浮窗，四组、七行叶子 | 行数少，但仍要搜索和分组，避免再做一种底卡 |
| 改值 | 选中叶子上 Enter 与 Space 循环；不关窗 | 和 Skills 的 Space 开关一样，手不离开列表 |
| 权限模式 | 独占三态，只改当前会话，不写文件 | 与 Shift+Tab 一致；避免把 `always-approve` 静默记到下次启动 |
| Follow-up | `queue` / `steer`，写 `follow_up_behavior`，并更新本进程内存 | 与 `/queue`、`/steer` 已有写盘一致 |
| Startup model | 只写顶层 `model` | `/model` 继续只改当前会话 |
| 阈值 | 五档循环，写 `auto_compact_threshold_percent`，本会话下一次判定用新值 | 顶栏变色和自动压缩共用这一个百分比 |
| Run / Edit | `expanded` / `collapsed`，写 `run_edit_cards`；只作用于之后新建和恢复出来的 `bash`、`search_replace` | 开合状态不进会话文件，已有卡片分不出默认值和手动操作 |
| 运行中的 Run | 选 `collapsed` 时创建即为折叠，结束后不自动打开 | 完成时再折叠会改视口，也盖过「手动开合保持」 |
| 主题 | `oscura` / `terminal`，写 `theme`，下一帧重绘 | 今天只有一套界面色；第二项只把底色和正文交给终端 |
| 加载优先级 | 启动时仍是 CLI > `NANOBUILD_*` > 文件 > 内建默认 | 浮窗写入文件，并把本进程里该项的生效值改成刚选的值。下次启动时命令行仍优先于文件 |
| 坏值 | 未知或非字符串的 `theme` / `run_edit_cards` 落入内建默认，不让整份配置加载失败 | 与 `follow_up_behavior` 的非字符串回落同一档。`theme = true` 不能在 TOML 反序列化阶段报错 |

## 3. 命令

| 输入 | 结果 |
| --- | --- |
| `/settings` | 打开浮窗 |
| `/settings` 后还有参数 | `InvalidUsage`，usage：`/settings` |

斜杠表新增一行：帮助文案 `Change session preferences`，Tab 补全 `/settings `，无参数 ghost。`/help` 的命令组因此出现同一行。不往 Keyboard 组加键。

`/settings` 与 Help、MCP、Skills、Resume 互斥，并关掉 copy / status / model / rename / queue 底卡和 slash、`@` 下拉。输入优先级在 skills 之后、底卡之前：

`permission > delete > rewind > picker > help > mcps > skills > settings > queue / model / status / copy / rename > slash > @`

浮窗打开计入 `modal_overlay_open`。Esc、点窗外、点 `[X]` 关闭。Ctrl+C 关掉它，与另外四张浮窗相同。

NullView 不托管这张窗。命令不改配置、不送给模型，留下一条系统说明 `settings require a TUI`。

## 4. 浮窗内容

分组顺序和叶子顺序固定：

| 组 | 叶子标签 | 右侧当前值 |
| --- | --- | --- |
| Agent | Permission mode | `default` / `accept-edits` / `always-approve` |
| Agent | Follow-up behavior | `queue` / `steer` |
| Models | Startup model | 模型 id |
| Compaction | Auto-compact threshold | `85%` 这种百分数 |
| Appearance | Run and Edit cards | `expanded` / `collapsed` |
| Appearance | Timestamps | `on` / `off` |
| Appearance | Theme | `oscura` / `terminal` |

标签和值都是英文，与底栏、斜杠命令一致。搜索匹配组名、标签和当前值，大小写不敏感。组头 `←` / `→` 折叠，规则与 Help 相同。选中的设置行用 `→` / `l` 展开一行说明，`←` / `h` 收起；说明不改当前值，几行可以同时展开。值放在行右侧；宽度不够时先截标签，值尽量留住。

搜索栏聚焦时，Space 进入查询，Enter 把焦点交回第一条可见叶子，两者都不改当前值。只有列表里选中叶子时，Enter 和 Space 才循环该行。

打开浮窗时，权限、follow-up、阈值、Run / Edit、时间戳、主题显示本进程正在用的值。Startup model 显示文件顶层 `model`（没有该键则是 `grok-4`），即使这次进程是用命令行模型启动的。整份重读失败时 toast `config.toml: {简短错误}`，Startup model 沿用上次成功读到的文件值，窗仍打开。顶层 `model` 能读到、但 `[[models]]` 解析失败时，新 id 插到上次名单前面，循环可以离开这一项。

## 5. 各行行为

### 5.1 Permission mode

显示与底栏同一个词：`bypass` 为真时是 `always-approve`，否则 `accept-edits` 为真时是 `accept-edits`，否则 `default`。

循环与 Shift+Tab 相同，三态互斥：

`default → accept-edits → always-approve → default`

切到某一档时另两档关掉。成功后的 toast 文案和 kind 用现有的权限循环通知，不新写一句。不写 `config.toml`。运行中的回合可以改，下一工具调用按新档询问或放行。

### 5.2 Follow-up behavior

循环 `queue → steer → queue`。写入 `follow_up_behavior`，并更新本进程里 `/steer`、`/queue` 已经在用的那份内存。toast 与对应斜杠命令相同。

已经排着的行不改通道。下一句 Enter 按新模式走。写盘失败则内存和行上的值都保持原样。

### 5.3 Startup model

右侧显示文件顶层 `model`。该键不存在时显示内建默认 `grok-4`。这不是当前会话模型；会话模型仍只由 `/model` 和启动参数决定。

候选项与 `/model` 同一份 `[[models]]` 重读规则：缺名单时名单等于当前这一行显示的 id；重复 id 后者覆盖并 toast 一次；TOML 坏掉时 toast，沿用上次成功读到的名单。文件里的 id 不在名单中时，把它插在名单最前，避免一循环就把它写丢。

Enter / Space 沿名单循环，把选中的 id 写入顶层 `model`。不调用会话换模型，不改 `context_window` / `max_completion_tokens`。下次启动仍是 CLI `--model` > `NANOBUILD_MODEL` > 这个文件键 > `grok-4`。

### 5.4 Auto-compact threshold

循环档位：`70 → 80 → 85 → 90 → 95 → 70`。写入 `auto_compact_threshold_percent`。本会话的顶栏变色和**下一次**自动压缩判定用新百分比。已经开始的压缩继续用它开始时的百分比，不取消、不重跑。

当前生效值不在这五档里时（命令行、环境变量或手写的其他 1–100），右侧照实显示那个数，例如 `73%`。再按 Enter 时，选五档里严格大于它的最小档；没有则回到 `70`，并写盘、更新本会话。

启动优先级不变：`--auto-compact-threshold` > `NANOBUILD_AUTO_COMPACT_THRESHOLD` > 文件 > `85`。闸门、每轮次数、Hard 和 suppress 仍以压缩策略 spec 为准，只是 Auto 比较的百分比改为本会话当前值，默认仍是 85。

同一进程里的 `/new` 和 `/resume` 换上新会话时，新采样器沿用本进程当前百分比，不回到启动时那份 `SamplerConfig`。顶栏和自动压缩用的是同一个数。

### 5.5 Run and Edit cards

循环 `expanded → collapsed → expanded`。写入 `run_edit_cards`。

| 值 | 新建 `bash`、`search_replace` | 恢复历史时没有开合记录的这两类 |
| --- | --- | --- |
| `expanded` | 展开 | 展开 |
| `collapsed` | 折叠 | 折叠 |

两类都含运行中、已完成、失败和取消。`collapsed` 的 Run 仍显示现有标题（描述和状态菱形）；Edit 仍显示文件名和 `+N/-M`。流式输出、完成、失败、焦点和缩放都不按这项重写 `collapsed`。用户手动展开或折叠过的卡片保持原样。

换这项不扫描当前滚动区。`/resume` 和 `replace_items` 按**当时**的设置重新初始化，因为会话文件不记录开合。

`write_file`、`read_file`、`list_dir`、`grep`、MCP、Skill、Thought、活动组、`get_task_output`、`kill_task` 的默认开合不变。权限询问卡不变。

### 5.6 Timestamps

循环 `on → off → on`。写入 `show_timestamps`。下一帧生效，不要求重启。

`on` 时每条用户消息的第一行右侧有钟点。当场会话是 `5:54 PM`；当天回放是 `17:54`；跨天回放是 `09-24 17:54`。助手正文、工具行和思考卡不打钟点。你之后再发出去的用户消息各自再带一个。

`off` 隐藏全部钟点，正文收回右侧那 11 列。再开回 `on` 时，已有用户消息的钟点重新出现。

缺省、无法识别的字符串、以及非字符串都是 `on`。没有成功 toast。

### 5.7 Theme

循环 `oscura → terminal → oscura`。写入 `theme`。下一帧整屏按新主题画，不要求重启。

`oscura` 就是今天 `tui/theme.rs` 的全部常量，包括底色 `#030304` 和正文 `#E6E6E6`。

`terminal` 只改两处：

- 清屏、未上色单元格的背景用终端默认色（`Color::Reset`），不再铺 `#030304`。
- 直接画在该背景上的助手正文前景用终端默认色。
- 用户条上的文字仍是 `#E6E6E6`。用户条底仍是 `#2A2F38`，若这里也改成终端前景，浅色终端上会变成深字压深底。

以下保持 `oscura` 的色值：用户条底、边框、选中条、`DIM`、`MUTED`、工具路径和输出、diff、分支紫、失败红、写入金、运行蓝、权限词、权限卡、代码高亮（Tokyo Night）。

清单卡片不直接引用这些常量。绘制读取 `todo_palette(theme)` 返回的 `TodoPalette`。`oscura` 和 `terminal` 现在返回同一套。新主题在 `todo_palette` 里加一支，设置切换后下一帧使用新配色。

今天有三处把颜色混进 `#030304`：状态行扫带的暗部、流式光标格子的底、折叠且未选中的 Run 菱形。`terminal` 下不再做这三次混合。暗部和菱形改为把该状态色自身变暗；光标格子的背景用 `Color::Reset`。

`StreamingTail` 的前景呼吸保持两个主题共用的现有公式，包括它现在与 `#030304` 的混合。`terminal` 不改这段前景。

## 6. 写入与加载

新增或继续使用的文件键：

| 键 | 合法值 | 缺省或无法识别 |
| --- | --- | --- |
| `follow_up_behavior` | `queue` / `steer` | `queue`（已有） |
| `model` | 非空 id | 启动默认 `grok-4`（已有） |
| `auto_compact_threshold_percent` | `1`–`100` | `85`（已有） |
| `run_edit_cards` | `expanded` / `collapsed` | `expanded` |
| `show_timestamps` | `on` / `off` | `on` |
| `theme` | `oscura` / `terminal` | `oscura` |

写盘失败（IO 或 TOML 无法解析）时，该行内存值不动，Danger toast `config.toml: {简短错误}`。没有配置路径时同样：Danger toast `config.toml: missing config path`，内存不动。权限模式不写盘，仍然切换。成功写盘后，权限和 follow-up 用第 5 节已有 toast；另外几行不再加成功 toast，右侧新值就是反馈。

手写的 `auto_compact_threshold_percent = 73` 仍然能加载。浮窗只在用户循环之后才把它收成五档之一。

README 的斜杠列表加入 `/settings`。配置示例加入 `theme` 和 `run_edit_cards`。`follow_up_behavior`、`model`、`auto_compact_threshold_percent` 的原有说明保留，并补一句浮窗会改这三个键。

## 7. 测试

库内测试，共享前缀 `settings_`，一次 `cargo test -p nanobuild --lib --offline -- settings_`。至少覆盖：

1. `settings_parses_bare_command_and_rejects_args`：`/settings` 进入命令；多一个参数是 `InvalidUsage`，usage 为 `/settings`。
2. `settings_slash_entry_help_and_tab`：斜杠表有该命令，帮助文案和 Tab 补全如上。
3. `settings_modal_lists_rows_in_group_order`：四组、七叶，顺序与第 4 节相同。
4. `settings_enter_and_space_cycle_without_closing`：列表聚焦时，每行 Enter 与 Space 都前进一档，窗还在。搜索聚焦时 Space 只进查询。
5. `settings_permission_cycle_is_exclusive_and_session_only`：三态与 Shift+Tab 一致，配置文件无新的权限键。
6. `settings_follow_up_persists_and_updates_live_route`：写成 `steer` 后，回合运行中且输入框有正文的下一句 Enter 走注入；写失败时内存仍是 `queue`。
7. `settings_startup_model_writes_file_and_leaves_session_model`：顶层 `model` 改变，当前会话模型不变。
8. `settings_threshold_updates_header_and_next_check`：`85` 到 `90` 后顶栏阈值变 90；进行中的压缩不重跑。生效值 `73` 时显示 `73%`，Enter 后变成 `80` 并写盘。
9. `settings_run_edit_collapsed_applies_to_new_and_replay_only`：新的和重放的 `bash`、`search_replace` 折叠；已经展开的条目不变；`write_file` 与 `read_file` 仍折叠。
10. `settings_terminal_theme_resets_bg_and_body_fg`：清屏底和助手正文是 Reset；用户条文字仍是 `#E6E6E6`；底栏 `always-approve` 仍是 `FAILED`。
11. `settings_unknown_theme_and_run_edit_fall_back`：非法字符串加载成功，主题为 `oscura`，开合为 `expanded`。
12. `settings_null_view_does_not_write`：NullView 不改文件。
