# TUI Skills / MCP / Resume / Help 独立浮窗

日期：2026-09-14  
状态：浮窗、叶子列、未选中标题 `FG`、`/ to search`、分割线、Skills `[disabled]`、Resume 去时间分组并可展开已落地。Resume 近全屏、6 行源文本已落地；就地展开不钉顶见 `2026-09-15-tui-resume-fullscreen-design.md`（待实施）。  
范围：把 `/skills`、`/mcps`、`/resume`、`/help` 从 transcript 底部 8 行卡片，改成 Grok Build 式独立浮窗（搜索栏 + 可折叠分组 + 底栏快捷键）。Skills/MCP/Help 居中 `large()`；Resume 近全屏。  
参考：Grok Build `modal_window.rs`、`picker.rs`、`extensions_modal.rs`；Codex `codex-rs/tui/src/resume_picker.rs`（`render_expanded_session_details`、`Type to search`、全屏 overlay）。不移植 Tab、vim、embedded 无边框、footer 可点、Codex Filter/Status/Sort、Ctrl+E、Codex 无边框整页。点窗外关窗见 §7。叶子列视觉参考 Codex 会话列表（未选中留空列、选中 `›`），选中色用主题紫而不是 Codex 暖黄。  
修订：

- `2026-09-11-tui-mcps-skills-overlay-design.md` 的**展示形态**（§4 卡片叠层、`allocate_screen` 占底卡槽、标题里塞快捷键）。斜杠解析、调用预检、Space 写盘、busy、回退表格、InputEvent 仍以那份为准。资格徽章 `user/model` 的**展示**以本文件 §5.3 为准（覆盖 overlay spec §4.2 徽章表）。
- `2026-09-11-tui-resume-picker-polish-design.md` 的**展示形态**（8 行底卡）。相对时间（折叠行右侧短串）、只搜标题、`j`/`k` 不进查询、`d` 再 `y` 删除其它会话，仍以那份为准。时间分组展示以本文件为准：不再画 Today / This week / Older。
- `/help` 目前是同一套 8 行卡；本文件把它一并改成浮窗。命令列表来源仍是 `help_overlay_rows`。
- 2026-09-14 审核后锁定：Skills 分组在 `session_ui` 快照写入组枚举（不在 TuiView 猜 `user_dir`）；列表必须有滚动偏移；`overlay.selected` 不再表示当前可见行；四窗 setter 互斥；Ctrl+C 关掉全部四张（含 `/mcps` `/skills`）。
- 2026-09-14 方案 B：四窗共用 2 列符号槽（组头 `›`/`⌄`，不可折叠叶子未选中两个空格、选中 `›`）；选中叶子标题 `BRANCH` + `SELECT_BG`；点 `popup_area` 外关窗。不再画浮窗列表 `◆`。
- 2026-09-15 方案 A：未选中叶子标题、未选中组头标题用 `FG` `#E6E6E6`（组头仍 bold）。`DIM` `#6A6A6A` 只留给右侧栏、开合符、搜索栏、底栏、边框。选中行不变。不新增色值。
- 2026-09-15：空搜索提示改为 Codex `Type to search`；搜索栏与列表之间加暗色 `─`；Skills 开着不画徽章、关掉画 `[disabled]`；Skills 路径+描述跟在标题后，不贴右；Resume 去掉时间分组，选中会话 `←`/`→` 展开 Codex 详情块。同日补锁：展开按绘制高度命中/滚动、jsonl 尾扫 1 MiB、`metadata.created()` 失败画 `-`。
- 2026-09-15（晚）：Resume 改为近全屏（四周 1 格），不再用 `medium()` / `large()`。详情不内滚，底边裁切。见 `2026-09-15-tui-resume-fullscreen-design.md`。同日更晚：展开就地打开，不把标题钉到列表顶。
- 2026-09-15（对齐 Codex 源码）：Conversation 的「6」是非空源文本行，不是消息条数，也不是展开块视口高度。覆盖同日早先「6 条消息」的锁。
- 2026-09-15：Skills 搜索栏聚焦时 Space 进查询、列表不画选中态；覆盖早先「Skills Space 一律开关且不进查询」。
- 2026-09-15：四窗对齐 Grok picker：列表顶 `↑` 聚焦搜索；搜索聚焦时 `↓` 回第一条叶子；点搜索栏聚焦。搜索聚焦时动作键进查询。
- 2026-09-15：空搜索改回 ` / to search`。`/` 进入搜索；未聚焦时字母/空格不进查询，避免和 Skills Space 开关冲突。覆盖同日早先 `Type to search` / 打开即过滤。
- 2026-09-23：`/settings` 复用 Help 这档浮窗，见 `2026-09-23-tui-settings-design.md`。本文四窗的键位和 chrome 不变。
- 2026-09-30：Skills 叶子和诊断、Help 键位/命令展开后，标题行去掉已经在详情里重画的那段文字；折叠时标题行仍留截断预览。
- 2026-09-30：Skills 浮窗里选中叶子按 Enter 不再调用。组头 Enter 仍切换折叠。`/skills <name>` 与 `/<name>` 仍可调用。覆盖本文「操作语义与今日相同」里 Skills 叶子 Enter，以及 overlay spec §4.2 的叠层 Enter。

## 1. 目标与非目标

### 目标

- Skills、MCP、Resume、Help 各开一张**无 Tab** 的浮窗：圆角边框、标题、右上 `[X]`、搜索栏、分割线、可折叠分组（Resume 除外）、底栏快捷键。Skills/MCP/Help 居中；Resume 近全屏。
- 会话 transcript 仍画在四周；这四张窗不再占用 `allocate_screen` 的底卡槽。
- 打开后即可打字过滤。Skills / MCP / Help 仍按 §5.3 分桶；Resume **不平铺时间桶**，按 mtime 新→旧一条列表。
- Resume 选中会话可用 `←`/`→` 展开/折叠，详情块对齐 Codex `render_expanded_session_details`（字段与 Conversation 预览），Enter 仍 resume。
- 操作语义与今日相同：Enter / Space / `r` / Resume `d` `y`、busy、toast、写盘、回退表格。

### 非目标

- 多 Tab 扩展中心、Hooks / Plugins / Marketplace / Workflows。
- `/model`、`/copy`、`/rewind` 列表、`/status`、`/rename`、`/queue`、权限卡、`/delete`、slash / `@` 下拉：保持现有底卡或下拉。
- 移植 Grok 的 vim 模式、footer 快捷键可点、embedded/minimal 无边框、Grok `FoldInfo` 字段表。
- Codex Filter `[Cwd]` / Status / Sort、Ctrl+E、Ctrl+T transcript overlay、Ctrl+O 密度、Codex 无边框整页 picker、nerd 分支图标 ``、Assistant markdown 渲染器。Resume 近全屏仍用本仓库浮窗 chrome，见 fullscreen spec。
- Codex 式两行叶子（标题下一行时间 / git 分支）和 Codex 选中暖黄。折叠态时间 / 来源 / 状态仍在同一行右侧栏。
- 改 `SetSkillEnabled`、写盘、斜杠解析、Skill 名规范化、MCP 连接、会话删除磁盘语义。
- 持久化 MCP `enabled`、从 TUI 增删服务器、OAuth。
- 用模型生成 Conversation 摘要。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 形态 | 共享 chrome + 共享分组列表，四份内容 | Grok 也是一份 `ModalWindow`、多份内容；四套边框会漂 |
| Tab | 无 | 用户明确不要多 Tab；nanobuild 没有 Hooks/Plugins |
| 范围 | 只改 Skills / MCP / Resume / Help | 目录型长列表才需要搜索+分组 |
| 尺寸 | Skills/MCP/Help = Grok `large()`；Resume = 近全屏（屏减 2） | `large()` 比 `medium()` 矮，对话更塞；全屏才能一次放下详情。见 fullscreen spec |
| 关闭 `[X]` | ASCII `[X]`，点它关窗 | 用户截图是 `[X]`；不引入 Grok `✗` 在部分终端变 tofu |
| 点窗外 | 关窗，点击不落到 scrollback | 用户明确要；MouseUp 仍走 `modal_pointer_capture` |
| 叶子列 | 四窗同一套 2 列符号槽；不可折叠叶子未选中留空、选中 `›` + 紫标题 | 对齐 Codex 未选中缩进；选中用 `BRANCH` 而不是暖黄 |
| 搜索 | `/` / ↑ / 点击进入；空态 ` / to search`；未聚焦时字母不进查询 | 对齐 Grok picker；避免 Space 和打字抢键 |
| 分割线 | 搜索栏下一行暗色 `─`，四窗共用 | 用户对照 Grok：搜索与列表之间要有线，不要空缝 |
| 折叠键 | 组头上 `←`/`→`/`h`/`l`；叶子上 `h`/`l` 仅搜索聚焦时进查询；**Resume 叶子** `←`/`→` 展开详情 | 不移植 Ctrl+E |
| 分组 | Skills 来源；MCP 状态；Resume **无组头**；Help 现成两段 | 用户认为 Today/7 day 分组奇怪 |
| Skills 徽章 | 开着不画；关掉 `[disabled]` + `ACCENT_ERROR` | `user/model` 是调用入口，不是开关；Space 才是 enable |
| Skills 右栏 | 跟在标题后空 2 格，不贴右 | 贴右会把路径+描述甩到窗口最右边 |
| Resume 展开 | 同时一条；只在选中且展开时画详情；点行只选中 | 对齐 Codex `expanded_thread_id` + `is_selected` |
| 选中 | 视图按 **name/path/group id** 保住；query 与折叠集只在 `TuiView` | 刷新不丢过滤；actor 仍只推数据快照 |
| 底卡槽 | 这四张 `slash_rows` 计 0 | 背后会话铺满，窗叠在整帧上 |

## 3. 架构

两层，不是四套窗。

```text
tui/modal_window.rs   chrome：Clear、圆角边框、标题、[X]、底栏、搜索栏、分割线、行 painter；Skills/MCP/Help 居中 `large()`，Resume `full()`
tui/modal_list.rs     查询、折叠、可见行、滚动偏移、选中钳位
session_ui            数据快照；Skills 条目在此写入组枚举；Resume 条目带展开所需元数据
TuiView               持有 chrome + 一份列表视图状态；四窗 setter 互斥；Resume 展开 id 与 Conversation 缓存
extensions_ui         纯函数：分组枚举、分类、组头文案、skill 徽章、resume 详情行（不依赖 ratatui）
```

**Chrome** 每帧根据配置画框，返回 content 矩形给列表。无 Tab 栏。不处理业务键。

**列表** 把「组 + 行」画进 content：搜索栏 → 分割线 → 扁平可见行（组头 + 未折叠且命中过滤的叶子）。Resume 不画组头，可见行全是叶子。选中下标是**可见行**下标（只有可点选的组头/叶子），不是数据下标，也不是绘制行下标。Resume 展开的详情只增加**绘制高度**，不进可见行、不可选。滚动条按**会话条数**算 thumb（不要用标题+详情总行数）。`ensure_visible` 保证选中标题行在窗口内；展开不钉顶。点击按绘制 y 命中（见 §5.3 / §7）。几何与「详情不内滚 / 不钉顶」见 fullscreen spec。

**快照 vs 视图状态：**

| 在 session_ui 快照里 | 只在 TuiView 里 |
| --- | --- |
| Skill 行（含组枚举）/ 诊断、MCP 服务器与工具、resume 条目（含 mtime 与展开元数据）、help 的 session id | `query`、折叠组集合、滚动偏移、选中身份（可见行）、Resume `expanded` path、Conversation 预览缓存 |

`McpsOverlay.selected` / `SkillsOverlay.selected` / `HelpOverlay.selected` **不再表示当前可见行**。键盘、滚轮、绘制、Enter/Space/`r`/`d` 只读 `ModalListState`。快照里的 `selected` 可留着给旧测试编译，导航不得再 `move_list_selection(&mut overlay.selected, overlay.items.len())`。

打开一张窗：清空另外三张浮窗，并关掉 copy / status / model / rename / queue / slash / `@`（与今日「一张操作叠层」相同）。四个 `set_*` 都必须互斥：`set_skills_overlay(Some)` 清 picker/help/mcps，`set_session_picker(Some)` 清 mcps/skills/help，反之亦然。权限 / delete / rewind 确认仍优先：出现时**不画**浮窗，状态可仍开着；它们收下键盘。`/new` `/clear` `/resume` 换会话、`/delete` 确认、rewind 成功：关掉全部浮窗。Ctrl+C 关掉全部四张（含今日漏掉的 mcps/skills）并仍发 `CtrlC`。

同一时刻最多一张浮窗。后打开的取代先打开的。

回退视图（`NullView`、测试假视图）仍走今日多行表格 / help 的 `system` 列表，不画浮窗。TUI 承接时禁止把目录 dump 进 transcript。

## 4. Chrome 与布局

### 4.1 几何

对齐 Grok `compute_modal_dims` / `ModalSizing`：

| | Skills / MCP / Help（`large`） | Resume（`full`） |
| --- | --- | --- |
| 宽 | `0.9 * 屏宽`，夹在 `min(屏宽-4, 140)` 与 `min_width=60` 之间，最后再 `min(屏宽)` | `屏宽 - 2`（不要 `saturating_sub(4)`，不要 max 140，不要 `.max(min_width)`） |
| 高 | `屏高 - 2 * v_margin`，`v_margin=7` | `屏高 - 2`（`v_margin=1`） |
| 位置 | 水平居中、垂直居中 | `(1, 1)` |
| 内边距 | `h_pad=2`，内容上方 `v_pad=2`，底栏至少 2 行 | `v_pad=1`，其余同左 |

先 `Clear` 整个窗矩形，再画 `BorderType::Rounded` 边框（nanobuild 卡片同款圆角，不是 Grok 直角）。边框色用现有 `DIM`；标题加粗，夹在顶边 `─` 里，形如 `─ Skills ─`。Resume 近全屏细则见 fullscreen spec。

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

### 4.4 搜索栏与分割线

content 垂直顺序（Help 多一行字幕）：

```text
[Help only] session {id}     1 行 DIM
搜索栏                        1 行
────────                       1 行 DIM `─`（U+2500），铺满 content 宽
列表（含滚动条）               其余
```

分割线四窗都画，在搜索栏和列表之间，不要留空行冒充分割。对齐 Grok `picker.rs` `render_divider`。

PageUp/PageDown 步长是**分割线之下**的列表可视行数。

## 5. 分组、搜索、键位

### 5.1 搜索（共用）

搜索栏永远是分割线之上那一行（Help 则在 session 字幕下面）。

- 空查询且未聚焦：DIM 占位 ` / to search`（前导空格，对齐 Grok picker ` / to search`）。
- 聚焦或查询非空：` search: {query}`。光标（反色块）只在搜索栏聚焦时画在末尾（只追加 / Backspace，不在查询串里移动；`←`/`→` 留给折叠或 Resume 展开）。聚焦时同时把**终端光标**移到该格，IME 预编辑跟搜索栏而不是底部输入框。
- 空查询且未聚焦时按 `/`：聚焦搜索栏（query 仍空，占位换成 ` search: ` + 光标）。**未聚焦时其它可打印字符不进查询**（Space 才能当开关）。已聚焦后 `/` 写入 query。粘贴会聚焦搜索；粘贴串若以 `/` 开头且当时 query 为空，丢掉那一个前导 `/`。
- 四窗与 Grok picker 相同：列表第一行再 `↑` 聚焦搜索栏（列表不画选中）；搜索聚焦时 `↓` 回到第一条叶子。点搜索栏同样聚焦。搜索聚焦时 Space / 动作字母进查询；未聚焦时才走开关、删除、重连。
- Esc：若搜索栏聚焦或 query 非空，先取消聚焦并清空 query（不关窗）；两者都空时关窗。
- 匹配：大小写无关子串（不是模糊 / 子序列）。`code` 能命中 `code-review`；`cd` 或 `/code` 不能。
- Backspace：删一个 Unicode 标量；已空则无操作（不关窗）。
- 粘贴：写入 query（去掉控制字符），与今日 Resume 相同。
- 查询变化后：选中钳到仍可见的同一身份。身份消失时：若该行的组头还在，选组头；否则选最近可见行。可见为空时 `selected = 0`，Enter / 动作键对叶子为空操作。Resume 的 `expanded` path **不**因过滤而清除：被滤掉时不画详情；该会话重新可见且仍是选中时再画（对齐 Codex 保住 `expanded_thread_id`）。
- 清查询后折叠集恢复：若当前叶子所在组被折上，选中落到该组头（与「折叠掉当前叶子所在组」同一条规则）。Resume 无组头，清查询后选中仍按 path 钳叶子。

**谁进查询、谁不进：**

| | 进查询 | 不进查询（动作） |
| --- | --- | --- |
| 四窗共用 | **仅搜索聚焦时**的可打印字符、Space、Backspace、粘贴 | 未聚焦时的字母（不开始过滤）、`↑` `↓`、PageUp/PageDown、`Enter`、`Esc`、组头 `←` `→` `h` `l`、空查询 `/`（聚焦搜索）、点搜索栏 |

PageUp/PageDown 的步长是**分割线之下**的列表可视行数，不是旧卡的 8。
| Skills | `j` `k`（当叶子）；搜索聚焦时的 Space | 搜索未聚焦时的 Space（开关）、`r`/`R`（重扫） |
| MCP | `j` `k`、Space（吞掉，不进查询也不开关） | `r`/`R`（重连） |
| Resume | Space（标题里有空格）、`h` `l`（当叶子） | `j` `k`（移动）、`d`、武装时的 `y` `n`、**叶子上的 `←`/`→`（展开/折叠详情）** |
| Help | `j` `k`、Space（吞掉） | Enter（吞掉） |

叶子上的 `h`/`l`：只有搜索已聚焦才进查询。组头上的 `h`/`l` 只折叠。Resume 叶子上的方向键 `←`/`→` 不进查询。

查询非空时：**忽略**折叠集，命中组全部展开；不清空折叠集。清查询后按原折叠集画。Resume 无折叠集。

组头可见，当且仅当组内至少一行叶子可见。组标签本身也可匹配：查询命中组名时，该组**全部**叶子视为命中（例如 Skills 搜 `user` 列出 User 组全部 skill）。Resume 无组标签。

无命中：列表区只画 `No matches`，Enter 为空操作。

### 5.2 折叠与选中

组头可选中。默认全部展开。折叠集按组 id 存。Resume 不画组头，没有折叠集。

四窗（Skills / MCP / Resume / Help）共用同一套行 chrome，符号占**固定 2 列**（1 个字形 + 1 个空格）。组头和叶子的标题左缘对齐。浮窗列表**不再画 `◆`**。

```
⌄ User (2 skills)
  presentations  ~/.agents/skills  Read, create or edit PowerPoint…
› catchup [disabled]  ~/.agents/skills  Resume a previous session…
```

Resume（无组头）：

```
  当前更改的代码修复了什么              2h ago
› 当前代码更新了什么                    2h ago
```

选中并展开后，标题行之下追加详情（见 §5.3），符号槽改为 `⌄`。

| 行 | 符号槽（2 列） | 标题 | 选中时 |
| --- | --- | --- | --- |
| 组头，折叠 | `› `（U+203A），`DIM` | `{label} ({n} …)`，`FG` + bold | 符号仍 `DIM`；标题仍 `FG` + bold；整行 `SELECT_BG` |
| 组头，展开 | `⌄ `（U+2304），`DIM` | 同上 | 同上 |
| 不可折叠叶子，未选中 | 两个空格（与 `› ` 同宽，标题仍缩进） | `FG` `#E6E6E6`；Skills 关掉时名字 `DIM` | — |
| 不可折叠叶子，选中 | `› ` | `BRANCH` `#C4B5FD` + bold | 整行 `SELECT_BG`；`›` 也是 `BRANCH`。不用 Codex 暖黄、不用 `WRITING` |
| Resume 选中且展开 | `⌄ ` | 同上紫标题 | `SELECT_BG`；详情行见 §5.3，不进选中 |
| 可折叠叶子（仅 MCP 服务器），折叠 | `› `，未选中 `DIM` | 未选中 `FG` | 选中：符号仍是开合符（不换成空槽）；`›`/`⌄` 与标题都用 `BRANCH` + bold；`SELECT_BG` |
| 可折叠叶子（仅 MCP 服务器），展开 | `⌄ `，未选中 `DIM` | 同上 | 同上 |

不可折叠叶子 = Resume 会话（折叠态）、Skills（含诊断）、Help 键位/命令。它们未选中也必须占符号槽，否则标题会顶到组头 `›`/`⌄` 那一列。Resume **不要**做成 MCP 那种未选中也画开合符：未选中永远空槽，只有选中才 `›`/`⌄`（对齐 Codex `selection_marker`）。

MCP 展开后的工具行仍不可选：符号槽留空，标题列再缩进 2 列后画工具名，不进 `modal_row_hits`。↑↓ 仍跳过。Resume 详情不是独立可见行，↑↓ 跳过；点击按绘制 y 命中所属叶子（§7），不把详情当成单独 selected。

**右侧栏对齐：**

| 窗 | 右侧栏 | 对齐 |
| --- | --- | --- |
| Resume | 短相对时间（`2h ago`） | 贴右，`DIM` |
| MCP | 状态与工具数 | 贴右，`DIM` |
| Help | 说明 | 贴右，`DIM` |
| Skills（含诊断） | 短路径 + 描述 / kind 文案 | **标题块后空 2 格**接着画，不贴窗口右边，`DIM` |

超宽时省略号截断。未选中标题不用 `DIM`（Skills 关掉的名字除外，见 §5.3）。FollowTitle 选中行仍要把行铺到 `width`（`SELECT_BG` 通栏），不要只盖住标题+右栏那一段。

- 搜索栏、底栏、边框、分割线、MCP 不可选工具行、Resume 详情标签与树线仍 `DIM`。不新增主题 token。`[disabled]` 用已有 `ACCENT_ERROR`。
- 点组头：选中并切换折叠。点叶子：只选中（Resume **不**因此展开）。
- 搜索栏：未聚焦空查询占位 ` / to search`；按 `/`、列表顶 `↑` 或点搜索栏聚焦后为 ` search: {query}` + 末尾反色块光标。
- 这四张开着时，TUI 底栏不再重复旧卡的 `type to filter · …` hint。

- 组头 `←` / `h`：已展开则折叠；已折叠则无操作。
- 组头 `→` / `l`：已折叠则展开；已展开则无操作。
- 组头 `Enter`：切换折叠。鼠标点组头同样切换折叠。
- 组头 Space：Skills **不**批量开关；MCP / Help 仍吞掉；Resume 无组头。
- 组头 `d`（Resume）/ `r`（MCP）：空操作。Skills 的 `r` 仍重扫整个 catalog。
- 折叠掉当前选中叶子所在组：选中落到该组头。
- Resume 叶子 `→`：展开当前选中会话（已展开则无操作）。`←`：折叠（已折叠则无操作）。同时只记录一条 `expanded` path。详情只画在「当前选中且 path == expanded」的那一行（对齐 Codex `is_selected && expanded_thread_id`）。换选中后详情隐藏，但 `expanded` 仍保留：再选回来不用再按 `→`。过滤掉该会话也不清 `expanded`。`e` / Ctrl+E **不**展开。

打开时选中**第一组的第一条叶子**（不是组头）。没有叶子则选中第一组头。Resume 选中第一条会话。打开 Resume 时 `expanded = None`。

组头文案：`{label} ({n} {noun})`。`n` 是过滤后可见叶子数（查询空则为组内总数）。空组不画。

可见行顺序：按 §5.3 的组顺序，每组「组头 +（未折叠时）叶子」。MCP 展开的工具行紧跟所属服务器，仍不可选，↑↓ 跳过（与今日相同）。Resume 可见行 = 过滤后的会话叶子，mtime 新→旧。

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

叶子行折叠时：`name`（关掉则后面跟徽章）+ 短来源（扫描根 `SkillInfo.source`）+ 截断 description，当作预览。`←`/`→` 展开后，标题行只留 `name`（和徽章，若有）+ 短来源；完整 description 只画在标题下面的详情里，标题上不再留截断预览。再折叠后预览回到标题行。`inner_width < 40`：只画 name（和徽章，若有）。否则折叠时来源与描述争剩余宽度，描述截到 `min(60, 剩余)`，超出加 `…`。路径（以及折叠时的描述）跟在标题块后空 2 格，**不要**走共用 painter 的贴右逻辑。诊断行同样 FollowTitle。折叠时标题是父目录名（取得到才写）+ kind + 截断 message（与 kind 相同则不写 message），右侧是短路径。展开后标题去掉 message，完整 message 只出现在详情里；message 为空或与 kind 相同时没有详情。再折叠后 message 回到标题。

徽章（覆盖 overlay spec §4.2）：

| 状态 | 展示 |
| --- | --- |
| `enabled == true` | 不画徽章，不写 `enabled` / `user` / `model` / `user/model` / `none` |
| `enabled == false` | 名字后一格 `[disabled]` |

`[disabled]` 必须是独立 span，色 `ACCENT_ERROR` `#DC5A64`：

- 未选中：名字 `DIM`，徽章 `ACCENT_ERROR`，符号槽两个空格。
- 选中：`›` + 通栏 `SELECT_BG` + 名字 `BRANCH` + bold；徽章仍 `ACCENT_ERROR`（不跟着重色变紫）。选中行铺满 `width`。

Space 仍写 `[skills].disabled`，语义仍按 overlay spec §5。诊断 kind 文案、`r` 重扫仍按 overlay spec §4.2 / §5。选中叶子（Skill 或诊断）按 Enter 无 `InputEvent`，不关窗。诊断行 Space 仍为空操作。选中组头时 Space 为空操作（不批量开关），Enter 仍切换折叠，`r` 仍重扫整个 catalog。无 Plugin / Bundled。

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

无组头。`list_session_paths` 已按 mtime 新→旧；视图保持该顺序，过滤后仍新→旧。删除 `Today` / `This week` / `Older` 展示（`ResumeAgeGroup` 可从 UI 路径拿掉）。

`SessionPickerEntry` 在现有 `path` / `title` / `detail` / `modified` 上增加展开所需字段（打开列表时扫 jsonl，与今日取 title 同一趟，不另开模型）：

| 字段 | 来源 |
| --- | --- |
| `id` | 会话文件名 UUID stem（`session_id` 解析失败则展开时 Session 值只画标题） |
| `created_at` | 第一条非 environment-context 的 User `created_at`（RFC3339）；没有则 `std::fs::Metadata::created()`（birth time）；再没有或调用失败则 `None`（画 `-`）。**不要**用 Linux `ctime`（那是变更时间，不是创建时间） |
| `modified` | 文件 mtime（Updated 与右侧短时间都用它） |
| `git_branch` | 会话里第一条 environment context 的 `<git_branch>`；没有则 `None`（画 `no branch`） |
| cwd | 不写进每条也能画：会话按当前 handle cwd 存，Directory 用 `shorten_cwd(cwd, home)` |

折叠行右侧栏仍是短相对时间（`just now` / `Nm ago` / `Nh ago` / `Nd ago`），贴右，只搜标题，不搜 `ago`、不搜 uuid。无其它会话：不打开窗，仍 `no previous session to resume`。

Enter：叶子恢复并关窗（展开着也 resume）。`d` 再 `y` 删除其它会话，语义同 resume polish spec。列表仍不含当前会话。

**展开块**对齐 Codex `render_expanded_session_details` + `render_transcript_preview_lines`（`codex-rs/tui/src/resume_picker.rs`）。画在选中标题行下面。详情行**没有** `SELECT_BG`（只有标题行有选中底）。

前缀 4 列 `  │ `（U+2502，两侧空格；最后一条**绘制**行改 `  └ `）。元数据标签 `DIM`、左对齐宽度 **10**，标签和值之间 2 格，值 `FG` 按剩余宽度截断。`Conversation:` 单独一行（`"  │ " + "Conversation:"`），**不**走 10 列标签槽。

```
  │ Session:    {title} ({id})
  │ Created:    17 minutes ago · 2026-05-02 14:31:08
  │ Updated:    now · 2026-05-02 14:48:19
  │ Directory:  ~/work/ossp/nanobuild
  │ Branch:     main
  │
  │ Conversation:
  │ {预览}
  └ {最后一条绘制行}
```

规则：

- Session：有 title 与 id 则 `{title} ({id})`；缺一则画有的那个；都缺画 `-`。
- Created / Updated：有时间戳则 `{long relative} · {YYYY-MM-DD HH:MM:SS}`。long relative 对齐 Codex `format_relative_time_long`（`now` / `1 minute ago` / `17 minutes ago` / `1 hour ago` / `2 hours ago` / `1 day ago` / `21 days ago`）。`(now - ts)` 小于 0（时钟回拨）按 0 秒 → `now`。绝对时间按 UTC `Naive` 格式化（与 Codex 单测相同），不写时区后缀。缺时间画 `-`。Updated 用 `modified`，没有则回退 `created_at`。
- Directory：`shorten_cwd`；cwd 不可用则 `-`。
- Branch：有分支只写分支名（不移植 ``）；没有写 `no branch`（这一行始终在）。
- Conversation：展开时同步读该 jsonl（不在打开列表时预加载全部）。对齐 Codex `MAX_TRANSCRIPT_PREVIEW_LINES`（`codex-rs/tui/src/resume_picker_transcript_preview.rs` 的 `append_transcript_preview_text`）。产品常量名 `TRANSCRIPT_PREVIEW_MAX_LINES`（替换错误的 `TRANSCRIPT_PREVIEW_MAX_MESSAGES`）：**6 是 trim 后非空的源文本行，不是消息条数，也不是终端绘制行数，更不是展开块的视口高度**。
  从文件尾部按新→旧走 User / Assistant 条目，跳过 environment-context User、整条 `content` trim 为空、以及 ToolResult / Reasoning / System / SessionMeta。对每条消息再按 `text.lines()` 从后往前取 trim 非空行，填满剩余名额；凑满 6 行即停。收集完后反转成从上到下由旧到新。
  每条 `TranscriptPreviewLine` 只含一行源文本（不含 `\n`）。绘制时按 `列表内宽 - 4` 换行；一条很长的源文本可以占多行终端，所以画出的 Conversation 行数可以大于 6。续行仍用 `│`，**全部绘制行里的最后一行**才用 `└`。
  **不要**把整条消息当一行塞进去；**不要**给展开块再加 N 格高 clamp（fullscreen spec 仍否决限高）。一条 20 行的 user 提示只露它最后 6 行非空源文本。
  User 斜体 `FG`；Assistant 纯文本 `DIM`（不移植 `render_assistant` markdown）。空预览仍先画 `Conversation:` 头，再 `└ No transcript preview available`（斜体 DIM）。读失败同样保留 `Conversation:` 头，└ 行换成 `Could not load transcript preview`。
- 读盘：只扫文件**尾部最多 1 MiB**（对齐 Codex `MAX_LEGACY_TRANSCRIPT_PREVIEW_SCAN_BYTES`）。超大 jsonl 不从头读。预览按 path 缓存在 TuiView，同一会话再展开不重读；列表 `Some → Some` 刷新时清掉已删除 path 的缓存。

**绘制 / 点击 / 滚动（Resume 展开时）：**

今日实现是「1 条可见行 = 1 格 y」。展开后必须按绘制高度走，否则点下面的会话会点错行。详情**没有**独立滚动（fullscreen spec）：不要 `detail_scroll`，不要限高内滚。

- 可见行仍只有可选中的叶子（Resume 无组头）。`selected` / `j` `k` / 滚轮 / PageUp/Down 按可见行下标换会话，到顶/底 clamp。
- 绘制时：未展开叶子占 1 行；选中且 `path == expanded` 的那条占 `1 + 实际画出的详情行`。详情从标题下画到 `list_area` 底边，多的不画。
- 展开不改 `scroll`（不要 `scroll = selected`）。折叠、换条、绘制都走叶子 `ensure_visible`（标题在窗口内即可，不强制置顶）。`resume_list_view_rows()` 按 `full()` 算。
- 点击按**绘制 y** 命中：落在标题或已画出的详情上，都选中这条会话；点详情不切换展开、不 resume。落在其它叶子标题上则选中那条（不展开）。
- 滚动条 thumb 按**会话条数**，不是标题+详情总行数。会话数不超过可视行时不画滚动条，即使详情在视觉上溢出。
- PageUp/PageDown 步长仍是列表区高度能放下的可见叶子数（不要按详情行数翻页）。

**Help**

组：`Keyboard` → `Commands`。叶子是今日 `help_overlay_rows` 里 `heading == false` 且不是 session 行的那些；`heading == true` 的「Keyboard」「Commands」行**升格为组头**，不要再当叶子画一遍。session 行升格为字幕，不再可选。

名词：省略，用 `Keyboard (n)` / `Commands (n)`。

搜索：键位、命令名、说明、组标签。只浏览：Enter / Space 吞掉。

叶子折叠时：键位或命令名，说明截断后贴右。展开后标题只留键位或命令名，说明只出现在下面。再折叠后说明回到标题右侧。

### 5.4 底栏

查询空且未武装删除：

| 窗 | 快捷键 |
| --- | --- |
| Skills | `↑/↓ nav` · `space toggle` · `r reload` · `←/→ expand` · `Esc close` |
| MCP | `↑/↓ nav` · `Enter tools` · `r reconnect` · `←/→ fold` · `Esc close` |
| Resume | `↑/↓ nav` · `Enter select` · `d delete` · `←/→ expand` · `Esc close` |
| Help | `↑/↓ nav` · `←/→ fold` · `Esc close` |

Resume 武装删除：`y confirm · n cancel`。查询非空时底栏不变（不把 query 写进标题；query 只在搜索栏）。

### 5.5 Esc / `[X]` / 点窗外 / Ctrl+C

| 手势 | Resume 武装删除 | 搜索聚焦或 query 非空 | 否则 |
| --- | --- | --- | --- |
| Esc | 解除武装 | 取消聚焦并清空 query，恢复完整列表与折叠集 | 关窗 |
| `[X]` | 关窗 | 关窗 | 关窗 |
| 点窗外 | 关窗 | 关窗（不先退搜索） | 关窗 |
| Ctrl+C | 关窗，仍发 `CtrlC` | 同左 | 同左 |

Esc 关窗只发生在 `TuiView`，不发 `InputEvent`（与今日叠层相同）。点窗外与 `[X]` 同档：直接关整窗，不走 Esc 的「先清查询」。关窗时丢掉 Resume `expanded` 与 Conversation 缓存。

## 6. 刷新、busy、空态

**打开：** `/skills` `/mcps` `/help` `/resume` 仍只读当前快照，不重连、不重扫。打开是一次新的视图状态：query 空、全部展开、选中第一片叶子、Resume `expanded = None`。

**就地刷新（窗开着）：**

| 事件 | 行为 |
| --- | --- |
| Skills reload / toggle / catalog 更新 | 按 skill name / `d:{path}` 保住选中；query 与折叠集留在视图 |
| MCP 状态变化 / reconnect 完成 | 按 server name 保住选中和工具展开集 |
| Resume 列表内删除 | 重列；按 path 保住选中；若删的是 expanded 则 `expanded = None`；删空则关窗，同一句 `no previous session to resume` |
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
| 可见组头 | 未选中时只选中该行；该行已是选中项时再点击才切换折叠（与键盘 Enter 相同） |
| 可见叶子标题 | 选中该行；不触发 Enter；Resume **不**展开 |
| Resume 详情行 | 按绘制 y 命中所属会话：选中该会话，不切换展开、不 resume |
| MCP 工具行 | 吞掉，不改选中 |
| 窗内其它区域（搜索栏、分割线、底栏、内边距、边框） | 吞掉，不关 |
| 窗外（`popup_area` 不含的格子） | **关窗**；这次按下设置 `modal_pointer_capture`，随后 MouseUp / Drag 不落到 scrollback / 输入框 / 工具标题 |
| 滚轮 | 在可见行上移动选中，与今日叠层相同；不关窗 |
| 底栏快捷键 | 不可点 |

Resume 展开后，`modal_row_hits` 的 y 必须按绘制高度累加，不能再 `list_area.y + visible_index`。点详情矩形选中所属叶子，但不把这次点击当成组头折叠或 Enter。

不新增双击调用。`/copy` `/status` `/model` `/rename` `/queue` 底卡仍是点窗外吞掉不关。

## 8. 数据与模块边界

```text
modal_window.rs    几何、Clear、圆角框、标题、[X]、底栏、搜索栏、分割线、行 painter（含右栏对齐、可选徽章）
modal_list.rs      查询、折叠、可见行、滚动偏移、选中钳位；Resume 可跳过组头
extensions_ui.rs   纯函数：skill 分组、mcp 分组、组文案、`[disabled]` 判定、resume 详情字段格式化、Conversation 行抽取
session_ui.rs      快照仍是 McpsOverlay / SkillsOverlay / SessionPickerEntry / HelpOverlay
TuiView            四窗互斥、键鼠、Resume expanded/缓存、把动作变成现有 InputEvent
card.rs            这四张不再贡献 slash_rows
```

`SessionView` 方法签名保持：`set_mcps_overlay` / `set_skills_overlay` / `set_help_overlay` 返回 bool；`set_session_picker` 仍推 resume 列表。`TuiView` 返回 true 并画浮窗。假视图仍 false / 忽略。

Skills 快照：`SkillsOverlayItem::Skill { skill, group: SkillModalGroup }`（诊断仍是 `Diagnostic(...)`，组固定 `Diagnostics`）。`build_skills_overlay(skills, diagnostics, selected_key, user_dir, home)` 调用 `classify_skill_source`。Resume 快照带 `modified`、`id`、`created_at`、`git_branch`。MCP 组由 `McpServerStatus` 纯函数得出，不必改快照。

共用行 painter 增加：

- 右栏模式：`Trailing`（贴右，Resume/MCP/Help）与 `FollowTitle`（标题后 2 格，Skills 的 skill 行和诊断行）。
- 可选徽章 span（文本 + 色）。不要把 `[disabled]` 编进 label 再整段染色。
- FollowTitle 选中行仍 `pad` 到 `width`，`SELECT_BG` 通栏。

`set_*` 刷新语义：`None → Some` 重置 `ModalListState`（空 query、全展开、`fresh`）并清 Resume expanded/缓存；`Some → Some` 保留 query / 折叠 / 滚动 / expanded（若 path 仍在），按 identity 保住选中（含 Resume 删除后的重列）。

`InputEvent` 不新增：仍是 `SkillsReload`、`SkillsToggle { name }`、`McpsReconnect { server }`、`Line("/skills <name>")`、`ResumeSession`、`DeleteListedSession`、`CtrlC`。

选中身份（刷新 / 过滤用）：

| 窗 | 叶子 | 组头 |
| --- | --- | --- |
| Skills | skill name 或 `d:{path}` | `project` / `user` / `config` / `diagnostics` |
| MCP | server name | `ready` / `attention` / `disabled` |
| Resume | path | 无 |
| Help | 稳定 label（`Esc`、`/skills`） | `keyboard` / `commands` |

## 9. 测试

不把 PTY 当门槛。单测覆盖：

**Chrome / 布局**

- Skills/MCP/Help 使用 large 几何并居中；Resume 使用 `full()`（`100×40` 上 `98×38` 于 `(1,1)`）；`Clear` 后背后单元格不透出
- 标题、`[X]`、底栏文案；底栏过窄时折行，不裁掉最后一项
- 这四张开着时 `slash_rows == 0`，transcript 高度与无卡相同
- 宽 `< 20` 或高 `< 6` 不画，状态仍开
- 权限卡开着不画浮窗
- 可见行超过 content 时滚动，选中行始终在窗口内
- 四窗空搜索占位为 ` / to search`；未聚焦时字母不开始过滤
- 搜索栏下一行是 `─`；Help 为字幕 → 搜索 → `─` → 列表

**分组（纯函数）**

- `{user_dir}/skills` 与 `{home}/.agents/skills` → User
- `{cwd}/.nanobuild/skills`、`{cwd}/.agents/skills`、git 祖先同名 → Project
- `config.paths` 的其它根 → Config
- 诊断 → Diagnostics；空组不出现
- MCP：Ready+Connecting / Failed+AuthRequired / Disabled+Stopped
- Resume：打开后缓冲里没有 `Today` / `This week` / `Older`；第一条可见行是会话叶子
- Help：Keyboard / Commands；session 行不在组里

**搜索与折叠**

- 子串过滤；组标签命中则整组可见
- Skills `r`、MCP `r`、Resume `d`/`j`/`k` 不进查询
- Resume 空格进查询；Skills：搜索栏聚焦（`search:` 光标）时空格进查询，列表不画选中态；未聚焦时空格开关。↑↓ / Page / 点列表行取消搜索聚焦（不清查询），之后空格才开关
- 叶子 `h` 进查询；组头 `h` 折叠；Resume 叶子 `→` 不进查询
- Esc：Resume 先解除删除 → 清查询 → 关窗
- 查询非空时折叠被忽略；清查询后恢复；若当前叶子所在组被折上，选中落到该组头
- 无命中画 `No matches`，Enter 无 `InputEvent`

**键位（TuiView）**

- Space / `r` / Resume `d` `y` 发出与今日相同的 `InputEvent`。MCP Enter 仍展开工具，Resume Enter 仍恢复，Help Enter 仍吞掉。Skills 叶子 Enter 无 `InputEvent`
- 组头 Enter 不调用 Skill、不恢复会话、不展开 MCP 工具。Skills 叶子 Enter 同样不调用
- 点 `[X]` 关窗无事件；点窗外关窗、不选中工具、MouseUp 不进 scrollback；点行只选中（MCP 工具行不可点选；Resume 点叶子不展开）
- 不可折叠叶子未选中符号槽为两个空格、标题 `FG`；选中为 `› ` + `BRANCH` + `SELECT_BG`；组头未选中标题 `FG` + bold，开合符仍 `DIM`；组头选中不把 `⌄` 换成选中 `›`
- Skills / Help / Resume 折叠态叶子都不画 `◆`；MCP 服务器未选中仍用 `›`/`⌄` 开合
- Resume：`→` 后缓冲含 `Session:` / `Created:` / `Updated:` / `Directory:` / `Branch:` / `Conversation:`；选中符号为 `⌄`；详情行无 `SELECT_BG`；再 `←` 详情消失；Enter 仍 `ResumeSession` 并关窗
- 缺时间/目录画 `-`；空预览仍有 `Conversation:` 头，└ 为 `No transcript preview available`
- Conversation 抽取：最多 6 行非空源文本（从最新消息从后往前抠，不是 6 条完整消息，也不是展开块限高）；一条 20 行消息只留最后 6 行非空；跳过 environment-context / ToolResult；尾扫不超过 1 MiB；常量名 `TRANSCRIPT_PREVIEW_MAX_LINES`
- 相对时间时钟回拨 → `now`；`Metadata::created()` 失败 → Created `-`
- 展开后点击按绘制 y：点详情选中该会话且不展开切换；点详情下方另一条叶子选中那条
- 过滤掉 expanded 会话后再清查询：若该会话仍选中则详情还在，不必再按 `→`
- Ctrl+C 关掉 help/mcps/skills/picker 并发 `CtrlC`
- 打开 Skills 时 Resume 关掉（反向亦然）
- `/new` 后浮窗关闭

**Skills 徽章与右栏**

- 开着的行缓冲不含 `enabled`、`user/model`、`user`、`model`、`none`、`[disabled]`
- 关掉未选中：名字 `DIM`，`[disabled]` 为 `ACCENT_ERROR`
- 关掉选中：`›` + `SELECT_BG` + 紫标题，`[disabled]` 仍 `ACCENT_ERROR`
- 路径+描述（及诊断右栏）的起始列紧跟标题块（中间 2 格），不贴 `width - 1`
- 选中行 `SELECT_BG` 通栏（FollowTitle 也要 pad 到 `width`）

**刷新**

- reload 后按 name 保住选中与 query
- MCP reconnect 后保住 server name 与工具展开集
- Resume 删除后 `Some → Some` 按 path 保住选中与 query；删光关窗；删掉 expanded 则折叠
- `{user_dir}/skills` 的 Skill 出现在 User 组（`build_skills_overlay` 传入 user_dir，不是 TuiView 猜环境变量）

**回退**

- 假视图仍打印今日多行表格 / help `system` 行
- TUI 开着浮窗时 transcript 无目录 dump

现有 overlay / resume / help 卡测试里「8 行底卡、`card_layout`」的断言改为浮窗矩形；业务事件断言保持。把仍断言 ` / to search`、`Today (`、`user/model` 的测试改掉。

## 10. 文档

`README.md` / `README.zh-CN.md`：`/skills` `/mcps` `/help` 改为「居中浮窗，可搜索、按组折叠」；`/resume` 改为近全屏浮窗、可展开会话详情，不写时间分组。Space / `r` / `d` 语义不改。`/skills` 列表说明删掉 user/model eligibility：开着的 skill 不画徽章，关掉显示 `[disabled]`。不要写 `enabled` 字样。不写 Grok 的 Tab 名。

## 11. 验收清单

| ID | 情境 |
| --- | --- |
| W1 | `/skills` `/mcps` `/help` 打开居中圆角浮窗；`/resume` 近全屏（四周 1 格）；transcript 从缝里露出来；无底卡 |
| W2 | 无 Tab；四窗互斥 |
| W3 | 搜索栏空态 ` / to search`；其下一行 `─`；按 `/`（或 ↑ / 点击）进入搜索 |
| W4 | Skills 按 Project/User/Config/Diagnostics；`~/.nanobuild/skills` 在 User |
| W5 | MCP 按 Ready / Needs attention / Disabled |
| W6 | Resume 无 Today / This week / Older；按 mtime 平铺 |
| W7 | Help 按 Keyboard / Commands；session id 在字幕 |
| W8 | 组头可折叠；查询中强制展开命中组 |
| W9 | Skills 搜索聚焦时空格进查询、列表不画选中；未聚焦时空格开关。Resume 空格进查询 |
| W10 | Enter / `r` / `d` `y` / busy / 写盘与今日 overlay spec 一致 |
| W11 | `[X]` 关窗；点窗外关窗且不点穿 transcript |
| W12 | 窄于 20 列或矮于 6 行不画，Esc 仍关 |
| W13 | 回退视图仍是表格；TUI 不 dump 目录 |
| W14 | 列表超过 content 时滚动，选中行可见；Page 步长为分割线下可视行数 |
| W15 | `{user_dir}/skills` 在 User 组（快照写入，不靠 TuiView 猜环境） |
| W16 | 四窗不可折叠叶子：未选中无 `◆`、标题与选中行齐平、标题 `FG`；选中 `›` + `BRANCH` + `SELECT_BG`；右侧栏与开合符仍 `DIM` |
| W18 | 未选中组头标题 `FG` + bold；MCP 未选中服务器标题 `FG`，开合符 `DIM`；不可选工具行仍 `DIM` |
| W17 | MCP 服务器开合符不因选中而换成空列；工具行仍不可选 |
| W19 | Resume `→` 展开 Codex 字段块 + 最多 6 行 Conversation 源文本（可再换行）；就地展开不钉顶；详情不内滚、不另做限高，底边可裁；`←` 折叠；Enter 仍 resume；点标题不展开；点详情不 resume；详情无 `SELECT_BG` |
| W20 | Skills 开着无徽章；关掉 `[disabled]` + `ACCENT_ERROR`；skill 与诊断的右栏都跟在标题后；选中通栏底 |

未验证：真实 MCP 登录、手工极窄终端观感（与既有 overlay spec 相同）。

## 12. 行为变化摘要

| 今日 | 之后 |
| --- | --- |
| 四张都是 transcript 底 8 行卡 | Skills/MCP/Help 居中浮窗；Resume 近全屏；会话从缝里露出来 |
| 快捷键写在卡片标题 | 短标题 + 底栏 |
| Skills/MCP 无搜索 | 打开即过滤 |
| 空搜索曾改为 `Type to search` | 改回 ` / to search`；`/` 进入；未聚焦字母不进查询 |
| 扁平列表 | Skills/MCP/Help 可折叠分组；Resume 平铺 |
| Resume Today / This week / Older | 无组头，mtime 新→旧 |
| Resume 会话不可展开 | `←`/`→` 展开 Codex 详情 |
| Help 含可选中的 session 行与「Keyboard」标题行 | session 字幕；标题变组头 |
| Resume 过滤写在标题 `“query”` | 过滤只在搜索栏 |
| Skills 徽章 `user/model` | 开着无徽章；关掉 `[disabled]` |
| Skills 路径+描述贴右 | 跟在标题后 |
| 点窗外已吞掉（help） | 四张浮窗点窗外关窗；底卡仍吞掉不关 |
| 叶子 `◆` + 选中只加灰底 | 未选中留 2 列空槽、标题 `FG`；选中 `›` + 紫标题 + `SELECT_BG` |

## 13. PR Plan

浮窗主体、叶子列 chrome、未选中 `FG` 已合入。本修订一份 implementation plan，建议切成：

1. 共用搜索占位 + 分割线（四窗测试一起改）
2. Skills `[disabled]` + 右栏 FollowTitle
3. Resume 去时间分组 + `←`/`→` 展开详情

验收：W3、W6、W19、W20；`cargo test -p nanobuild --lib --offline`。

## 14. Open Questions

无。2026-09-15 设计对话已锁定：方案 A；展开内容对齐 Codex 源码；展开手势 `←`/`→`；点行只选中；Skills 开着不画 enable、关掉 `[disabled]`；路径+描述左移。同日补锁：绘制高度命中/滚动、1 MiB 尾扫、`created()` 失败画 `-`、过滤不清 `expanded`、诊断也 FollowTitle。同日晚覆盖：Conversation「6」= 非空源文本行（Codex `MAX_TRANSCRIPT_PREVIEW_LINES`），不是消息条数，不加展开块视口限高。同日更晚：展开就地打开，不钉顶（覆盖早先「标题置顶」）。
