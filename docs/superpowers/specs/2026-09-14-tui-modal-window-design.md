# TUI Skills / MCP / Resume / Help 独立浮窗

日期：2026-09-14  
状态：浮窗与叶子列已落地；本修订待实施（未选中标题 `FG`，右侧栏仍 `DIM`）  
范围：把 `/skills`、`/mcps`、`/resume`、`/help` 从 transcript 底部 8 行卡片，改成 Grok Build 式居中独立浮窗（搜索栏 + 可折叠分组 + 底栏快捷键）。  
参考：Grok Build `crates/codegen/xai-grok-pager/src/views/modal_window.rs`（`ModalWindow` chrome）、`picker.rs`（` / to search`）、`extensions_modal.rs`（按来源分组）。不移植 Tab、vim、embedded 无边框、footer 可点。点窗外关窗见 §7。叶子列视觉参考 Codex 会话列表（未选中留空列、选中 `›`），选中色用主题紫而不是 Codex 暖黄。  
修订：

- `2026-09-11-tui-mcps-skills-overlay-design.md` 的**展示形态**（§4 卡片叠层、`allocate_screen` 占底卡槽、标题里塞快捷键）。斜杠解析、调用预检、Space 写盘、busy、回退表格、InputEvent 仍以那份为准。
- `2026-09-11-tui-resume-picker-polish-design.md` 的**展示形态**（8 行底卡）。相对时间、只搜标题、`j`/`k` 不进查询、`d` 再 `y` 删除其它会话，仍以那份为准。
- `/help` 目前是同一套 8 行卡；本文件把它一并改成浮窗。命令列表来源仍是 `help_overlay_rows`。
- 2026-09-14 审核后锁定：Skills 分组在 `session_ui` 快照写入组枚举（不在 TuiView 猜 `user_dir`）；列表必须有滚动偏移；`overlay.selected` 不再表示当前可见行；四窗 setter 互斥；Ctrl+C 关掉全部四张（含 `/mcps` `/skills`）。
- 2026-09-14 方案 B：四窗共用 2 列符号槽（组头 `›`/`⌄`，不可折叠叶子未选中两个空格、选中 `›`）；选中叶子标题 `BRANCH` + `SELECT_BG`；点 `popup_area` 外关窗。不再画浮窗列表 `◆`。
- 2026-09-15 方案 A：未选中叶子标题、未选中组头标题用 `FG` `#E6E6E6`（组头仍 bold）。`DIM` `#6A6A6A` 只留给右侧栏、开合符、搜索栏、底栏、边框。选中行不变。不新增色值。

## 1. 目标与非目标

### 目标

- Skills、MCP、Resume、Help 各开一张**无 Tab** 的居中浮窗：圆角边框、标题、右上 `[X]`、搜索栏、可折叠分组、底栏快捷键。
- 会话 transcript 仍画在四周；这四张窗不再占用 `allocate_screen` 的底卡槽。
- 打开后即可打字过滤。各组有区分度的桶（见 §5），不是 Grok 那种经常只剩一组的来源标签。
- 操作语义与今日相同：Enter / Space / `r` / Resume `d` `y`、busy、toast、写盘、回退表格。

### 非目标

- 多 Tab 扩展中心、Hooks / Plugins / Marketplace / Workflows。
- `/model`、`/copy`、`/rewind` 列表、`/status`、`/rename`、`/queue`、权限卡、`/delete`、slash / `@` 下拉：保持现有底卡或下拉。
- 移植 Grok 的 vim 模式、footer 快捷键可点、embedded/minimal 无边框、`FoldInfo` 叶子详情展开。
- Codex 式两行叶子（标题下一行时间 / git 分支）和 Codex 选中暖黄。时间 / 来源 / 状态仍在同一行右侧栏。
- 改 `SetSkillEnabled`、写盘、斜杠解析、Skill 名规范化、MCP 连接、会话删除磁盘语义。
- 持久化 MCP `enabled`、从 TUI 增删服务器、OAuth。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 形态 | 共享 chrome + 共享分组列表，四份内容 | Grok 也是一份 `ModalWindow`、多份内容；四套边框会漂 |
| Tab | 无 | 用户明确不要多 Tab；nanobuild 没有 Hooks/Plugins |
| 范围 | 只改 Skills / MCP / Resume / Help | 目录型长列表才需要搜索+分组 |
| 尺寸 | Skills/MCP/Help = Grok `large()`；Resume = Grok `medium()` | 对齐源码，而不是目测 65% |
| 关闭 `[X]` | ASCII `[X]`，点它关窗 | 用户截图是 `[X]`；不引入 Grok `✗` 在部分终端变 tofu |
| 点窗外 | 关窗，点击不落到 scrollback | 用户明确要；MouseUp 仍走 `modal_pointer_capture` |
| 叶子列 | 四窗同一套 2 列符号槽；不可折叠叶子未选中留空、选中 `›` + 紫标题 | 对齐 Codex 未选中缩进；选中用 `BRANCH` 而不是暖黄 |
| 搜索 | 打开即过滤；动作键不进查询 | Resume 今日已是即输即滤；Skills Space 必须留给开关 |
| 折叠键 | 组头上 `←`/`→`/`h`/`l`；叶子上 `h`/`l` 进查询 | 避免 Resume/Skills 把 `h` 既当折叠又当搜索 |
| 分组 | Skills 来源；MCP 状态；Resume 滚动时间；Help 现成两段 | 三份列表不能都套 Grok 的 User/Project |
| 选中 | 视图按 **name/path/group id** 保住；query 与折叠集只在 `TuiView` | 刷新不丢过滤；actor 仍只推数据快照 |
| 底卡槽 | 这四张 `slash_rows` 计 0 | 背后会话铺满，窗叠在整帧上 |

## 3. 架构

两层，不是四套窗。

```text
tui/modal_window.rs   chrome：居中、Clear、圆角边框、标题、[X]、底栏
tui/modal_list.rs     查询、折叠、可见行、滚动偏移、选中钳位
session_ui            数据快照；Skills 条目在此写入组枚举
TuiView               持有 chrome + 一份列表视图状态；四窗 setter 互斥
extensions_ui         纯函数：分组枚举、分类、组头文案（不依赖 ratatui）
```

**Chrome** 每帧根据配置画框，返回 content 矩形给列表。无 Tab 栏。不处理业务键。

**列表** 把「组 + 行」画进 content：第一行搜索栏，其余是扁平可见行（组头 + 未折叠且命中过滤的叶子）。选中下标是可见行下标，不是数据下标。可见行数超过 content 高度时滚动，选中行始终落在窗口内；右侧画滚动条（与今日卡相同的 thumb/track，高度跟 content 而不是 8 行）。

**快照 vs 视图状态：**

| 在 session_ui 快照里 | 只在 TuiView 里 |
| --- | --- |
| Skill 行（含组枚举）/ 诊断、MCP 服务器与工具、resume 条目（含 mtime）、help 的 session id | `query`、折叠组集合、滚动偏移、选中身份（可见行） |

`McpsOverlay.selected` / `SkillsOverlay.selected` / `HelpOverlay.selected` **不再表示当前可见行**。键盘、滚轮、绘制、Enter/Space/`r`/`d` 只读 `ModalListState`。快照里的 `selected` 可留着给旧测试编译，导航不得再 `move_list_selection(&mut overlay.selected, overlay.items.len())`。

打开一张窗：清空另外三张浮窗，并关掉 copy / status / model / rename / queue / slash / `@`（与今日「一张操作叠层」相同）。四个 `set_*` 都必须互斥：`set_skills_overlay(Some)` 清 picker/help/mcps，`set_session_picker(Some)` 清 mcps/skills/help，反之亦然。权限 / delete / rewind 确认仍优先：出现时**不画**浮窗，状态可仍开着；它们收下键盘。`/new` `/clear` `/resume` 换会话、`/delete` 确认、rewind 成功：关掉全部浮窗。Ctrl+C 关掉全部四张（含今日漏掉的 mcps/skills）并仍发 `CtrlC`。

同一时刻最多一张浮窗。后打开的取代先打开的。

回退视图（`NullView`、测试假视图）仍走今日多行表格 / help 的 `system` 列表，不画浮窗。TUI 承接时禁止把目录 dump 进 transcript。

## 4. Chrome 与布局

### 4.1 几何

对齐 Grok `compute_modal_dims` / `ModalSizing`：

| | Skills / MCP / Help（`large`） | Resume（`medium`） |
| --- | --- | --- |
| 宽 | `0.9 * 屏宽`，夹在 `min(屏宽-4, 140)` 与 `min_width=60` 之间，最后再 `min(屏宽)` | `0.6 * 屏宽`，`max 120`，`min_width=44`，同样最后 `min(屏宽)` |
| 高 | `屏高 - 2 * v_margin`，`v_margin=7` | `v_margin=4` |
| 内边距 | `h_pad=2`，内容上方 `v_pad=2`，底栏至少 2 行 | `v_pad=1`，其余同左 |

水平居中、垂直居中。先 `Clear` 整个窗矩形，再画 `BorderType::Rounded` 边框（nanobuild 卡片同款圆角，不是 Grok 直角）。边框色用现有 `DIM`；标题加粗，夹在顶边 `─` 里，形如 `─ Skills ─`。

右上顶边画 5 格 ` [X] `（含两侧空格）。点击该矩形关窗。

底栏画在窗内底部，快捷键用 ` · ` 拼接，居中；不够宽则按 Grok `shortcuts_rows_needed` 向上折行。底栏**不可点**，只是提示。

宽 `< 20` 或高 `< 6`：**不画窗**（Grok 同样提前返回），状态仍开着，Esc / `[X]` / Ctrl+C 可关。

不移植 compact / embedded。

### 4.2 与 `allocate_screen`

这四张开着时，`slash_rows` **不要**再计入它们的行数。权限 / delete / rewind / slash / `@` / copy / status / model / rename / queue 仍走底卡槽。

绘制顺序：顶栏 → transcript → 输入框 → footer → **浮窗叠在整帧上**。输入框仍在，但浮窗开着时输入焦点不在 composer（对齐今日 help 卡 `unfocuses_input_box`）：可打印字符进搜索，不进 prompt。

### 4.3 标题

短标题，快捷键只在底栏：

| 窗 | 顶栏标题 | 额外 |
| --- | --- | --- |
| Skills | `Skills` | 无 |
| MCP | `MCP servers` | 无 |
| Resume | `Resume session` | 武装删除时改成 `Delete this session?`（底栏改 `y confirm · n cancel`） |
| Help | `Help` | content 里搜索栏**之上**一行 DIM `session {id}`，不进列表、不可选 |

## 5. 分组、搜索、键位

### 5.1 搜索（共用）

搜索栏永远是 content 里列表上方那一行（Help 则在 session 字幕下面）。

- 空查询且未聚焦：DIM 占位 ` / to search`（前导空格，对齐 Grok `picker.rs`）。
- 聚焦或查询非空：` search: {query}`。光标（反色块）只在搜索栏聚焦时画在末尾（只追加 / Backspace，不在查询串里移动；`←`/`→` 留给折叠）。聚焦时同时把**终端光标**移到该格，IME 预编辑跟搜索栏而不是底部输入框。
- 空查询时按 `/`：聚焦搜索栏（query 仍空，占位换成 ` search: ` + 光标）。查询非空时 `/` 写入 query（路径类检索）。直接键入可打印字符同样聚焦并写入（打开即可过滤）。粘贴走同一 `push_query_char`，因此粘贴串若以 `/` 开头且当时 query 为空，会丢掉那一个前导 `/` 并只聚焦。
- Esc：若搜索栏聚焦或 query 非空，先取消聚焦并清空 query（不关窗）；两者都空时关窗。
- 匹配：大小写无关子串（不是模糊 / 子序列）。`code` 能命中 `code-review`；`cd` 或 `/code` 不能。
- Backspace：删一个 Unicode 标量；已空则无操作（不关窗）。
- 粘贴：写入 query（去掉控制字符），与今日 Resume 相同。
- 查询变化后：选中钳到仍可见的同一身份。身份消失时：若该行的组头还在，选组头；否则选最近可见行。可见为空时 `selected = 0`，Enter / 动作键对叶子为空操作。
- 清查询后折叠集恢复：若当前叶子所在组被折上，选中落到该组头（与「折叠掉当前叶子所在组」同一条规则）。

**谁进查询、谁不进：**

| | 进查询 | 不进查询（动作） |
| --- | --- | --- |
| 四窗共用 | 未列出的无修饰可打印字符、Backspace、粘贴 | `↑` `↓` PageUp/PageDown、`Enter`、`Esc`（先取消搜索聚焦/清查询）、组头上的 `←` `→` `h` `l`、空查询时的 `/`（聚焦搜索栏） |

PageUp/PageDown 的步长是**当前列表可视行数**（content 里搜索栏/字幕之下的高度），不是旧卡的 8。
| Skills | `j` `k`（当叶子） | Space（开关）、`r`/`R`（重扫） |
| MCP | `j` `k`、Space（吞掉，不进查询也不开关） | `r`/`R`（重连） |
| Resume | Space（标题里有空格）、`h` `l`（当叶子） | `j` `k`（移动）、`d`、武装时的 `y` `n` |
| Help | `j` `k`、Space（吞掉） | Enter（吞掉） |

叶子上的 `h`/`l`：Skills / MCP / Help / Resume 都进查询。组头上的 `h`/`l` 只折叠。

查询非空时：**忽略**折叠集，命中组全部展开；不清空折叠集。清查询后按原折叠集画。

组头可见，当且仅当组内至少一行叶子可见。组标签本身也可匹配：查询命中组名时，该组**全部**叶子视为命中（例如 `today` 列出 Today 组所有会话）。

无命中：列表区只画 `No matches`，Enter 为空操作。

### 5.2 折叠与选中

组头可选中。默认全部展开。折叠集按组 id 存。

四窗（Skills / MCP / Resume / Help）共用同一套行 chrome，符号占**固定 2 列**（1 个字形 + 1 个空格）。组头和叶子的标题左缘对齐。浮窗列表**不再画 `◆`**。

```
⌄ Today (2)
  当前更改的代码修复了什么              2h ago
› 当前代码更新了什么                    2h ago
› Older (24)
```

| 行 | 符号槽（2 列） | 标题 | 选中时 |
| --- | --- | --- | --- |
| 组头，折叠 | `› `（U+203A），`DIM` | `{label} ({n} …)`，`FG` + bold | 符号仍 `DIM`；标题仍 `FG` + bold；整行 `SELECT_BG` |
| 组头，展开 | `⌄ `（U+2304），`DIM` | 同上 | 同上 |
| 不可折叠叶子，未选中 | 两个空格（与 `› ` 同宽，标题仍缩进） | `FG` `#E6E6E6` | — |
| 不可折叠叶子，选中 | `› ` | `BRANCH` `#C4B5FD` + bold | 整行 `SELECT_BG`；`›` 也是 `BRANCH`。不用 Codex 暖黄、不用 `WRITING` |
| 可折叠叶子（仅 MCP 服务器），折叠 | `› `，未选中 `DIM` | 未选中 `FG` | 选中：符号仍是开合符（不换成空槽）；`›`/`⌄` 与标题都用 `BRANCH` + bold；`SELECT_BG` |
| 可折叠叶子（仅 MCP 服务器），展开 | `⌄ `，未选中 `DIM` | 同上 | 同上 |

不可折叠叶子 = Resume 会话、Skills（含诊断）、Help 键位/命令。它们未选中也必须占符号槽，否则标题会顶到组头 `›`/`⌄` 那一列（Codex 未选中同样留空列）。

MCP 展开后的工具行仍不可选：符号槽留空，标题列再缩进 2 列后画工具名，不进 `modal_row_hits`。↑↓ 仍跳过。

- 右侧栏：Resume 相对时间、Skills 短路径/描述、MCP 状态与工具数、Help 说明；一律 `DIM`（选中行也不改成紫）。超宽时省略号截断。未选中标题不用 `DIM`：那是时间戳灰，对比度不够。
- 搜索栏、底栏、边框、MCP 不可选工具行仍 `DIM`。不新增主题 token。
- 点组头：选中并切换折叠。点叶子：只选中。
- 搜索栏：未聚焦空查询占位 ` / to search`；按 `/`（或开始输入）聚焦后为 ` search: {query}` + 末尾反色块光标。
- 这四张开着时，TUI 底栏不再重复旧卡的 `type to filter · …` hint。

- 组头 `←` / `h`：已展开则折叠；已折叠则无操作。
- 组头 `→` / `l`：已折叠则展开；已展开则无操作。
- 组头 `Enter`：切换折叠。鼠标点组头同样切换折叠。
- 组头 Space：Skills **不**批量开关；MCP / Help 仍吞掉；Resume 不武装删除。
- 组头 `d`（Resume）/ `r`（MCP）：空操作。Skills 的 `r` 仍重扫整个 catalog。
- 折叠掉当前选中叶子所在组：选中落到该组头。

打开时选中**第一组的第一条叶子**（不是组头）。没有叶子则选中第一组头。

组头文案：`{label} ({n} {noun})`。`n` 是过滤后可见叶子数（查询空则为组内总数）。空组不画。

可见行顺序：按 §5.3 的组顺序，每组「组头 +（未折叠时）叶子」。MCP 展开的工具行紧跟所属服务器，仍不可选，↑↓ 跳过（与今日相同）。

### 5.3 四张窗

**Skills**

组顺序：`Project` → `User` → `Config` → `Diagnostics`。名词：`skill` / `skills`（`n==1` 用单数）；Diagnostics 用 `Diagnostics (n)`，不加 skill。

分类发生在 **session_ui 组快照时**，写入每条 Skill 的组枚举。视图只读快照，不调用 `classify_skill_source`，不读 `NANOBUILD_HOME`。`open_skills_overlay` / `build_skills_overlay` 使用 `SessionWiring.skill_user_dir` 与 `skill_home`（与发现层同一份，不是 `dirs::home_dir()` 再猜一遍）。按 `Path` 比较，不要对 `display()` 字符串做后缀：

| 组 | 规则（先匹配先生效） |
| --- | --- |
| User | 扫描根 **等于** `{user_dir}/skills`（默认 `~/.nanobuild/skills` 或 `$NANOBUILD_HOME/skills`）或 `{home}/.agents/skills` |
| Project | 其余扫描根的末两段组件是 `.nanobuild`+`skills` 或 `.agents`+`skills`（cwd 与 git 祖先层） |
| Config | `config.paths` 展开后的其余根 |
| Diagnostics | `SkillDiagnostic` 行，永远最后 |

`~/.nanobuild/skills` 是 User，不是 Project：必须先比 `user_dir`，不能只看末两段。

叶子行布局、徽章、短路径、诊断 kind 文案、Enter 调用、Space 开关、`r` 重扫：仍按 overlay spec §4.2 / §5。诊断行 Enter/Space 仍为空操作。选中组头时 Space 为空操作（不批量开关），`r` 仍重扫整个 catalog。无 Plugin / Bundled。

搜索字段：完整 name + 完整 description + 组标签（不是截断后的展示串）；诊断另加 kind 文案、message、父目录名。不搜徽章、不搜绝对路径。

**MCP**

组顺序：

| 组 | 状态 |
| --- | --- |
| `Ready` | Ready、Connecting |
| `Needs attention` | Failed、AuthRequired |
| `Disabled` | Disabled、Stopped |

名词：`server` / `servers`。组内保持今日服务器顺序。

搜索：服务器名、`last_error`、工具名、组标签。只因工具名命中时仍显示该服务器（工具行是否展开不因此自动打开）。

Enter：组头切换折叠；服务器行切换工具展开（工具行不可选）。`r` 重连选中**服务器**（选中组头时 `r` 为空操作）。Space 吞掉。空列表文案与 overlay spec §4.1 相同，画在 content，不进底卡标题。

**Resume**

组顺序（打开列表时用当时的 `now` 算一次，之后不跳桶，与 `format_time_ago` 同源）：

| 组 | 条件 |
| --- | --- |
| `Today` | `now - mtime < 24h`（含时钟回拨 / `< 60s` 的 `just now`） |
| `This week` | `< 7` 天且不是 Today |
| `Older` | 其余 |

组标签：`Today (n)` / `This week (n)` / `Older (n)`，无名词。组内仍按 mtime 新→旧。

`SessionPickerEntry` 增加 `modified: SystemTime`（或等价年龄），供分组；`detail` 仍是 `just now` / `Nm ago` 等。

只搜标题 + 组标签，不搜 `ago`。无其它会话：不打开窗，仍 `no previous session to resume`。

Enter：组头折叠；叶子恢复并关窗。`d` 再 `y` 删除其它会话，语义同 resume polish spec。列表仍不含当前会话。

**Help**

组：`Keyboard` → `Commands`。叶子是今日 `help_overlay_rows` 里 `heading == false` 且不是 session 行的那些；`heading == true` 的「Keyboard」「Commands」行**升格为组头**，不要再当叶子画一遍。session 行升格为字幕，不再可选。

名词：省略，用 `Keyboard (n)` / `Commands (n)`。

搜索：键位、命令名、说明、组标签。只浏览：Enter / Space 吞掉。

### 5.4 底栏

查询空且未武装删除：

| 窗 | 快捷键 |
| --- | --- |
| Skills | `↑/↓ nav` · `Enter run` · `space toggle` · `r reload` · `←/→ fold` · `Esc close` |
| MCP | `↑/↓ nav` · `Enter tools` · `r reconnect` · `←/→ fold` · `Esc close` |
| Resume | `↑/↓ nav` · `Enter select` · `d delete` · `←/→ fold` · `Esc close` |
| Help | `↑/↓ nav` · `←/→ fold` · `Esc close` |

Resume 武装删除：`y confirm · n cancel`。查询非空时底栏不变（不把 query 写进标题；query 只在搜索栏）。

### 5.5 Esc / `[X]` / 点窗外 / Ctrl+C

| 手势 | Resume 武装删除 | 搜索聚焦或 query 非空 | 否则 |
| --- | --- | --- | --- |
| Esc | 解除武装 | 取消聚焦并清空 query，恢复完整列表与折叠集 | 关窗 |
| `[X]` | 关窗 | 关窗 | 关窗 |
| 点窗外 | 关窗 | 关窗（不先退搜索） | 关窗 |
| Ctrl+C | 关窗，仍发 `CtrlC` | 同左 | 同左 |

Esc 关窗只发生在 `TuiView`，不发 `InputEvent`（与今日叠层相同）。点窗外与 `[X]` 同档：直接关整窗，不走 Esc 的「先清查询」。

## 6. 刷新、busy、空态

**打开：** `/skills` `/mcps` `/help` `/resume` 仍只读当前快照，不重连、不重扫。打开是一次新的视图状态：query 空、全部展开、选中第一片叶子。

**就地刷新（窗开着）：**

| 事件 | 行为 |
| --- | --- |
| Skills reload / toggle / catalog 更新 | 按 skill name / `d:{path}` 保住选中；query 与折叠集留在视图 |
| MCP 状态变化 / reconnect 完成 | 按 server name 保住选中和工具展开集 |
| Resume 列表内删除 | 重列；按 path 保住选中；删空则关窗，同一句 `no previous session to resume` |
| 选中项消失 | 钳到最近合法可见行 |

busy、toast、写盘、`saved to config; press r to apply`：overlay spec §5 不动。turn / 队列 / compact / rewind / 进行中的 reload：Skills `r` / Space、MCP `r` toast `busy`，窗不关、不写盘。MCP initialize **不**挡 Space。

**空态（画在 content，不是底卡标题）：**

- Skills 无条目且无诊断：`No skills found` + 现有放置路径说明
- MCP 无服务器：`No MCP servers configured` + `Add [mcp_servers.<name>] in ~/.nanobuild/config.toml`
- 搜索无命中：`No matches`
- Help 不会空（至少两组）
- Resume 无条目：不打开窗

空态下列表不可选；`r` 在 Skills/MCP 空窗上仍可用（重扫/空列表 no-op 与今日相同）。

## 7. 鼠标

命中以 `modal_chrome.popup_area` 为准（圆角框外沿，含边框）。四窗同一套。

| 目标 | 行为 |
| --- | --- |
| `[X]` | 关窗（§5.5） |
| 可见组头 | 选中该行并切换折叠（与键盘 Enter 相同） |
| 可见叶子 | 选中该行；不触发 Enter |
| 窗内其它区域（搜索栏、底栏、内边距、边框） | 吞掉，不关 |
| 窗外（`popup_area` 不含的格子） | **关窗**；这次按下设置 `modal_pointer_capture`，随后 MouseUp / Drag 不落到 scrollback / 输入框 / 工具标题 |
| 滚轮 | 在可见行上移动选中，与今日叠层相同；不关窗 |
| 底栏快捷键 | 不可点 |

不新增双击调用。`/copy` `/status` `/model` `/rename` `/queue` 底卡仍是点窗外吞掉不关。

## 8. 数据与模块边界

```text
modal_window.rs    几何、Clear、圆角框、标题、[X]、底栏；返回 content Rect
modal_list.rs      查询、折叠、可见行、滚动偏移、选中钳位
extensions_ui.rs   纯函数：skill 分组、mcp 分组、resume 时间桶、组文案
session_ui.rs      快照仍是 McpsOverlay / SkillsOverlay / SessionPickerEntry / HelpOverlay
TuiView            四窗互斥、键鼠、把动作变成现有 InputEvent
card.rs            这四张不再贡献 slash_rows
```

`SessionView` 方法签名保持：`set_mcps_overlay` / `set_skills_overlay` / `set_help_overlay` 返回 bool；`set_session_picker` 仍推 resume 列表。`TuiView` 返回 true 并画浮窗。假视图仍 false / 忽略。

Skills 快照：`SkillsOverlayItem::Skill { skill, group: SkillModalGroup }`（诊断仍是 `Diagnostic(...)`，组固定 `Diagnostics`）。`build_skills_overlay(skills, diagnostics, selected_key, user_dir, home)` 调用 `classify_skill_source`。Resume 快照带 `modified`。MCP 组由 `McpServerStatus` 纯函数得出，不必改快照。

`set_*` 刷新语义：`None → Some` 重置 `ModalListState`（空 query、全展开、`fresh`）；`Some → Some` 保留 query / 折叠 / 滚动，按 identity 保住选中（含 Resume 删除后的重列）。

`InputEvent` 不新增：仍是 `SkillsReload`、`SkillsToggle { name }`、`McpsReconnect { server }`、`Line("/skills <name>")`、`ResumeSession`、`DeleteListedSession`、`CtrlC`。

选中身份（刷新 / 过滤用）：

| 窗 | 叶子 | 组头 |
| --- | --- | --- |
| Skills | skill name 或 `d:{path}` | `project` / `user` / `config` / `diagnostics` |
| MCP | server name | `ready` / `attention` / `disabled` |
| Resume | path | `today` / `week` / `older` |
| Help | 稳定 label（`Esc`、`/skills`） | `keyboard` / `commands` |

## 9. 测试

不把 PTY 当门槛。单测覆盖：

**Chrome / 布局**

- Skills/MCP/Help 使用 large 几何，Resume 使用 medium；居中；`Clear` 后背后单元格不透出
- 标题、`[X]`、底栏文案；底栏过窄时折行，不裁掉最后一项
- 这四张开着时 `slash_rows == 0`，transcript 高度与无卡相同
- 宽 `< 20` 或高 `< 6` 不画，状态仍开
- 权限卡开着不画浮窗
- 可见行超过 content 时滚动，选中行始终在窗口内

**分组（纯函数）**

- `{user_dir}/skills` 与 `{home}/.agents/skills` → User
- `{cwd}/.nanobuild/skills`、`{cwd}/.agents/skills`、git 祖先同名 → Project
- `config.paths` 的其它根 → Config
- 诊断 → Diagnostics；空组不出现
- MCP：Ready+Connecting / Failed+AuthRequired / Disabled+Stopped
- Resume：23h → Today，2d → This week，8d → Older；时钟回拨进 Today
- Help：Keyboard / Commands；session 行不在组里

**搜索与折叠**

- 子串过滤；组标签命中则整组可见
- Skills Space / `r`、MCP `r`、Resume `d`/`j`/`k` 不进查询
- Resume 空格进查询；Skills 空格开关
- 叶子 `h` 进查询；组头 `h` 折叠
- Esc：Resume 先解除删除 → 清查询 → 关窗
- 查询非空时折叠被忽略；清查询后恢复；若当前叶子所在组被折上，选中落到该组头
- 无命中画 `No matches`，Enter 无 `InputEvent`

**键位（TuiView）**

- Enter / Space / `r` / Resume `d` `y` 发出与今日相同的 `InputEvent`
- 组头 Enter 不调用 Skill、不恢复会话、不展开 MCP 工具
- 点 `[X]` 关窗无事件；点窗外关窗、不选中工具、MouseUp 不进 scrollback；点行只选中（MCP 工具行不可点选）
- 不可折叠叶子未选中符号槽为两个空格、标题 `FG`；选中为 `› ` + `BRANCH` + `SELECT_BG`；组头未选中标题 `FG` + bold，开合符仍 `DIM`；组头选中不把 `⌄` 换成选中 `›`
- Skills / Help / Resume 叶子都不画 `◆`；MCP 服务器未选中仍用 `›`/`⌄` 开合
- Ctrl+C 关掉 help/mcps/skills/picker 并发 `CtrlC`
- 打开 Skills 时 Resume 关掉（反向亦然）
- `/new` 后浮窗关闭

**刷新**

- reload 后按 name 保住选中与 query
- MCP reconnect 后保住 server name 与工具展开集
- Resume 删除后 `Some → Some` 按 path 保住选中与 query；删光关窗
- `{user_dir}/skills` 的 Skill 出现在 User 组（`build_skills_overlay` 传入 user_dir，不是 TuiView 猜环境变量）

**回退**

- 假视图仍打印今日多行表格 / help `system` 行
- TUI 开着浮窗时 transcript 无目录 dump

现有 overlay / resume / help 卡测试里「8 行底卡、`card_layout`」的断言改为浮窗矩形；业务事件断言保持。

## 10. 文档

`README.md` / `README.zh-CN.md`：`/skills` `/mcps` `/resume` `/help` 改为「居中浮窗，可搜索、按组折叠」；Space / `r` / `d` 语义不改。不写 Grok 的 Tab 名。

## 11. 验收清单

| ID | 情境 |
| --- | --- |
| W1 | `/skills` `/mcps` `/resume` `/help` 打开居中圆角浮窗；transcript 在四周；无底卡 |
| W2 | 无 Tab；四窗互斥 |
| W3 | 搜索栏空态 ` / to search`；打开即可过滤 |
| W4 | Skills 按 Project/User/Config/Diagnostics；`~/.nanobuild/skills` 在 User |
| W5 | MCP 按 Ready / Needs attention / Disabled |
| W6 | Resume 按 Today / This week / Older |
| W7 | Help 按 Keyboard / Commands；session id 在字幕 |
| W8 | 组头可折叠；查询中强制展开命中组 |
| W9 | Skills Space 开关且不进查询；Resume 空格进查询 |
| W10 | Enter / `r` / `d` `y` / busy / 写盘与今日 overlay spec 一致 |
| W11 | `[X]` 关窗；点窗外关窗且不点穿 transcript |
| W12 | 窄于 20 列或矮于 6 行不画，Esc 仍关 |
| W13 | 回退视图仍是表格；TUI 不 dump 目录 |
| W14 | 列表超过 content 时滚动，选中行可见；Page 步长为可视行数 |
| W15 | `{user_dir}/skills` 在 User 组（快照写入，不靠 TuiView 猜环境） |
| W16 | 四窗不可折叠叶子：未选中无 `◆`、标题与选中行齐平、标题 `FG`；选中 `›` + `BRANCH` + `SELECT_BG`；右侧栏与开合符仍 `DIM` |
| W18 | 未选中组头标题 `FG` + bold；MCP 未选中服务器标题 `FG`，开合符 `DIM`；不可选工具行仍 `DIM` |
| W17 | MCP 服务器开合符不因选中而换成空列；工具行仍不可选 |

未验证：真实 MCP 登录、手工极窄终端观感（与既有 overlay spec 相同）。

## 12. 行为变化摘要

| 今日 | 之后 |
| --- | --- |
| 四张都是 transcript 底 8 行卡 | 居中浮窗，会话围在四周 |
| 快捷键写在卡片标题 | 短标题 + 底栏 |
| Skills/MCP 无搜索 | 打开即过滤 |
| 扁平列表 | 可折叠分组 |
| Help 含可选中的 session 行与「Keyboard」标题行 | session 字幕；标题变组头 |
| Resume 过滤写在标题 `“query”` | 过滤只在搜索栏 |
| 点窗外已吞掉（help） | 四张浮窗点窗外关窗；底卡仍吞掉不关 |
| 叶子 `◆` + 选中只加灰底 | 未选中留 2 列空槽、标题 `FG`；选中 `›` + 紫标题 + `SELECT_BG` |

## 13. PR Plan

浮窗主体与叶子列 chrome 已合入。本修订单 PR：

- **标题：** `fix(tui): brighten unselected modal titles to FG`
- **改动：** 只动 `modal_list_row_line` 未选中标题色（组头 / 叶子 / MCP 服务器）；单测把未选中标题从 `DIM` 改成 `FG`。
- **验收：** W16/W18；`cargo test -p nanobuild --lib --offline`。

## 14. Open Questions

无。未选中标题 `FG`、右侧栏仍 `DIM`、组头 `FG` + bold、开合符留 `DIM`，已在 2026-09-15 设计对话选定（方案 A）。
