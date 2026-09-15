# TUI Resume 近全屏展开

日期：2026-09-15  
状态：近全屏、`full()`、6 行源文本、滚动条按叶子已落地。就地展开（去掉 `scroll = selected` 钉顶）待实施。  
范围：只改 `/resume` 浮窗的几何与展开滚动模型。字段、`←`/`→`、点选、Enter、搜索、删除仍以 `2026-09-14-tui-modal-window-design.md` §5.3 为准。Conversation 抽取以 modal-window spec 为准（6 行源文本，不是 6 条消息）。  
参考：Codex `resume_picker.rs` `draw_picker`（`Render full-screen overlay`、详情插进列表、无详情内滚）。不移植 Codex 无边框整页、Filter `[Cwd]` / Status / Sort、Ctrl+E、两行叶子、选中暖黄。

覆盖：

- `2026-09-14-tui-modal-window-design.md`：Resume 尺寸从 Grok `medium()` 改为近全屏；展开后**不要**给详情单独做滚动。绘制高度命中仍有效，但不再把「详情撑破列表、用内滚阅读」当目标。Conversation「6」以 modal-window 同日晚修订为准（源文本行，不是消息）。
- `2026-09-11-tui-resume-picker-polish-design.md`：展示形态不再禁止近全屏；仍禁止 Codex 无边框 picker 和 Filter/Status/Sort。

修订：2026-09-15 晚，对齐 Codex `MAX_TRANSCRIPT_PREVIEW_LINES`：抽取最多 6 行非空源文本；仍不做展开块视口限高。同日更晚：展开**不**把标题钉到列表顶。对齐 Codex `toggle_selected_expansion`（只改展开态，不动 `scroll_top`）。覆盖本文早先「选中且展开：`scroll = selected`」。

## 1. 目标与非目标

### 目标

- Resume 浮窗铺满终端（四周各留 1 格），展开后元数据 + Conversation 尽量一次看完。
- 只有一套滚动：换会话。不要详情视口、不要 `detail_scroll`。
- 认会话（标题、时间、邻条）和读最近对话共用这一屏；邻条能露就露，详情太长则底边裁切。

### 非目标

- Skills / MCP / Help 仍是 `large()` 居中浮窗，不跟着铺满。
- 不套 `ModalSizing::large()`。`large()` 比 `medium()` 矮（`v_margin=7`），对话更塞不下。
- 不做详情内滚、展开块 N 格视口 clamp、到顶/底换条、底栏「scroll / nav」两套文案、`↑↓` 与 `j/k` 分流。抽取上限（6 行源文本）不是视口限高。
- 不移植 Grok Recap / Messages / Model / Source，不移植 Codex Filter / Status / Sort。
- 不实现 TUI 滑块拖拽（全项目从未做）。
- 不做展开块视口限高。Conversation 靠抽取上限变短：最多 6 行非空源文本（覆盖本文早先「不改抽取 / 仍 6 条消息」）。1 MiB 尾扫不变。细节以 modal-window spec §5.3 Conversation 为准。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 尺寸 | 近全屏，四周 1 格 | Codex 全屏才能一次放下详情；1 格边保留点窗外关窗 |
| 形态 | 同一套 chrome（标题、`[X]`、搜索、`─`、底栏、圆角） | 不是 Codex 无边框整页；四窗仍共享 `ModalWindow` |
| 详情滚动 | 无。抽出的预览行全部插入，底边裁切 | 内滚会让快滑误切会话，交互点太多 |
| 展开时列表 | 就地打开，不动 `scroll` | Codex 展开不改 `scroll_top`；上面的会话留下 |
| 换会话 | `↑↓` / `j k` / 滚轮 / Page 一律换条 | 折叠列表同一套；展开不改这套 |
| 滚动条 | 按会话条数，不按详情行数 | 详情不能滚，滑块不能假装能滚它 |
| 字段 | 仍 Codex 五字段 + Conversation | 只借 Codex 的全屏，不借 Grok 字段表 |

否决过的方案：手风琴限高 + `detail_scroll`（方案 A 内滚）；上下分栏（方案 B）；Resume 改 `large()`（变宽变矮）。

## 3. 几何

新增 `ModalSizing::full()`（名字可同义，但产品路径必须走这一档，不能复用 `medium` / `large`）：

```text
popup = Rect {
  x: 1,
  y: 1,
  width:  area.width.saturating_sub(2),
  height: area.height.saturating_sub(2),
}
```

`compute_modal_dims` 对 `full` 走**独立分支**：

```text
width  = area.width.saturating_sub(2)
height = area.height.saturating_sub(2)
```

**不要**再 `area.width.saturating_sub(4)`，**不要** `max_width=140`，**不要** `width_pct=0.9`，**不要** `.max(min_width)`。`min_width=44` 是 medium 的，套到 full 会在 22–45 列把窗撑到贴边、`x=0`，1 格边没了。full 不够 20×6 就不画，不要用最小值去抬尺寸。水平/垂直居中后恰好 `(1,1)`。

内边距：`h_pad=2`，`v_pad=1`（少占列表行）。底栏折行规则不变。

`100×40`：Resume `popup` = `98×38`，`x=1` `y=1`。同屏 Skills 仍 `90×26` 居中。`40×24`：full → `38×22` 于 `(1,1)`，不是 40 宽贴边。

宽 `< 20` 或高 `< 6`（算出来的 popup）仍不画窗，状态开着，Esc / `[X]` / Ctrl+C 可关。

点窗外：`(0, *)` / `(width-1, *)` / `(*, 0)` / `(*, height-1)` 落在 `popup_area` 外 → 关窗，语义与今日相同。

## 4. 展开与滚动

详情仍只画在「当前选中且 `path == expanded`」。字段、树线、空预览、读失败不变。Conversation 正文是抽出的最多 6 行源文本（可再换行），不是 6 条完整消息。

绘制：

- 可见行仍只有会话叶子。详情不进可见行、不可选、无 `SELECT_BG`。
- 未展开叶子占 1 行。展开那条占 `1 + 已画出的详情行`。详情从标题下一格往下画，画到 `list_area.bottom()` 为止，多出来的不画、不提供内滚。
- **不要**在选中且展开时设 `list.scroll = selected`。对齐 Codex：`→` / `←` 只改 `expanded`，不改 `scroll`。上面已经在窗口里的会话留在原位。绘制路径和键盘路径同一条规则：Resume 仍用叶子下标的 `ensure_visible`（标题在窗口内即可），**不要**每帧按展开态钉顶。删除 `resume_pin_selected_title` 以及 `resume_sync_scroll` 的 `pin_selected_title` 参数；不要留一个恒为 false 的钉顶分支。
- 详情短：下面的会话标题照常出现。详情长：后面的会话被裁在底边外。这两种都合法，不要为了「露出下一条」再做限高，也不要为了「给详情腾高度」把上面的会话滚走。
- 换条（`↑↓` / 滚轮 / Page）仍按叶子 `ensure_visible`，不必移植 Codex `rendered_height_between`（按展开像素高度去吃掉上方会话）。展开本身不是换条。

滚动条：`scrollbar_thumb(selected, n_leaves, view_rows)`。`n_leaves <= view_rows` 则不画，即使展开后详情在视觉上溢出。滑块位置只跟选中会话走。有无滚动条、列表是否让出 1 列 gutter，**只**看会话条数对可视行数；展开不得因为详情变长而突然出现滑块、把 Conversation 挤窄再多换行。

`ensure_visible` 的对象仍是选中**标题**（1 行叶子），不是详情最后一行，也不是「把展开块整块塞进窗口」。PageUp/Down 步长来自 `resume_list_view_rows()`，必须按 `full()` 几何算，不能写死 `medium()`。

不新增 `SessionPickerState.detail_scroll`。`expanded` 与 Conversation 缓存语义不变：过滤不清 expanded；`Some → Some` 且 path 仍在则保留；关窗丢掉。

## 5. 键鼠

底栏始终：

`↑/↓ nav · Enter select · d delete · ←/→ expand · Esc close`

武装删除时仍改标题和底栏，与今日相同。不要按展开与否换文案。

| 输入 | 行为 |
| --- | --- |
| `↑` `↓` `j` `k` 滚轮 | 换会话。展开着也换。到顶/底 clamp，不把多余滚轮送给详情 |
| PageUp/Down | 按分割线下列表可视行数翻会话，不是按详情行数 |
| `←` / `→` | 折叠 / 展开当前选中；只认方向键 |
| `h` `l` `e` 可打印字符 | 进查询 |
| Enter | `ResumeSession` 并关窗（展开着也是） |
| 点标题 | 选中，不展开 |
| 点已画出的详情行 | 选中所属会话，不切换展开、不 resume |
| 点窗外 / `[X]` | 关窗 |

命中仍按绘制 y：标题 1 行 + 实际画出来的详情行。`group_id: None`。未画出的详情没有命中矩形。

## 6. 模块

| 处 | 改什么 |
| --- | --- |
| `modal_window.rs` | `ModalSizing::full()` + `compute_modal_dims` 的 full 分支（屏减 2，不经过 min/max）；Resume 详情 painter 不动 |
| `app.rs` `render_resume_modal` | `sizing: full()`；展开时**不要** `scroll = selected` |
| `app.rs` `resume_list_view_rows()` | 必须用 `full()`，不得写死 `medium()`。Page / 键盘 `ensure_visible` 和绘制共用 |
| `app.rs` 滚动条 | Resume 用叶子条数，不用 `rows.len() + detail_lines.len()` |
| `app.rs` 键盘 | `↑↓`/`j k`/Page/`←`/`→` 之后走叶子 `ensure_visible`，禁止钉顶 |
| `modal_list.rs` | 不必为详情内滚加 API |
| `session_ui` / `extensions_ui` | 不改 |
| `crates/chat/src/session_preview.rs` | Conversation 抽取改为最多 6 行非空源文本（常量改名 `TRANSCRIPT_PREVIEW_MAX_LINES`）；1 MiB 尾扫不变 |

`medium()` 可以留着给几何对照单测。产品 Resume 路径（`render_resume_modal`、`resume_list_view_rows`，以及任何其它算 Resume 窗高的函数）不得再调用。

## 7. 测试

不把 PTY 当门槛。

- `100×40`：`full()` → popup `98×38` 于 `(1,1)`；`large()` 仍 `90×26` 居中。Resume 绘制走 `full`，Skills 走 `large`。
- `40×24`：`full()` → `38×22` 于 `(1,1)`，宽度不是 40。
- 点 `(0, 20)` 关 Resume；点窗内详情不关、不 resume。
- `resume_list_view_rows` 在 `100×40` 上大于 medium 几何（PageDown 一步能走到 medium 到不了的下标）。
- 展开非首条：`scroll` 与展开前相同（5 条会话、选中 `Pin2`、`80×24`：`scroll` 仍是 0）；列表里仍能看到它上面的会话（`Pin0`）。改掉 `resume_expand_pins_selected_title_to_top`。即使随后又走了绘制路径，也不得把 `scroll` 写成 `selected`。区分旧钉顶的信号是 `scroll == 0` 且 `Pin0` 仍可见；不要只断言 `Pin2` / `Session:`（今日钉顶时这两条已经成立）。
- 详情行数 > 剩余高度：底边裁切；`SessionPickerState` 无 `detail_scroll` 字段；`↑`/`↓`/滚轮只改 `selected`。
- 短详情：下一条标题仍画在详情后面。
- 3 条会话、展开后绘制行 > `view_rows`：不因详情而出现滚动条，列表右缘不让出 gutter。不要用 `80×24` 做这条：`full()` 后 list 约 15 行，3 条 + 空预览详情（约 8 行）仍 ≤ `view_rows`，`painted_total` 也不会出滑块。短终端（例如 `80×16`，`full()` list 约 7 行）才能让「详情把 painted 行撑过窗口」和「叶子数不够出条」分开。
- 20 条会话：有滚动条，thumb 跟 `selected` 走；展开不把 thumb 算法换成详情行数。
- 底栏在展开前后都是 `↑/↓ nav`，没有 `scroll`。
- 既有：`→` 后有 `Session:` / `Created:` / `Conversation:`；`←` 消失；Enter `ResumeSession`；点详情 `group_id: None`；`e`/`h`/`l` 进查询；过滤不清 expanded。
- Conversation：一条含 20 行非空文本的消息只抽出最后 6 行；8 条各 1 行的消息只留最新 6 行；展开块不另做 N 格高 clamp。

改掉仍断言 Resume `medium`（`60×32`、`ModalSizing::medium()`）或「thumb 按标题+详情总行数」的测试。

## 8. 文档

`README.md` / `README.zh-CN.md`：`/resume` 改为近全屏浮窗、可展开会话详情。不要写 Filter/Status/Sort、不要写详情内滚、不要写 `large`/`medium` 百分比。

## 9. 验收

| ID | 情境 |
| --- | --- |
| R1 | Resume 四周各 1 格；背后 transcript 只从这 1 格露出来 |
| R2 | Skills/MCP/Help 尺寸与位置不变 |
| R3 | 展开一次能看见元数据 + 最近 6 行源文本（可换行）；详情短时下面邻条仍能露出来；一条长提示不能铺满整窗 |
| R7 | 展开中间某条：它上面已在窗口里的会话还在；`scroll` 不因展开变成 `selected` |
| R4 | 快滑滚轮只换会话，不会「先滚对话再甩到下一条」——因为对话根本不单独滚 |
| R5 | `←`/`→`、点选、Enter、删除、搜索与 modal-window spec 一致 |
| R6 | 点 1 格边关窗；`[X]` / Esc 仍关 |

## 10. 行为变化摘要

| 今日 | 之后 |
| --- | --- |
| Resume 近全屏（屏减 2，四周 1 格） | 几何不变 |
| 展开非首条把标题钉到顶（`scroll = selected`），上面的会话消失 | 就地展开，上面的会话留下；详情向下长，底边可裁 |
| 滚轮换会话，裁掉的对话看不到 | 同样只换会话；窗够大，对话多半能看见 |
| 滚动条只对会话条数 | 不变 |
