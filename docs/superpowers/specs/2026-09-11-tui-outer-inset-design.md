# TUI 外壳左右留白与圆角输入框

日期：2026-09-11  
状态：已实现  
范围：全屏左右 inset；输入框改为圆角边框并落在 inset 里。  
参考：Grok `LayoutConfig.outer_hpad_left/right = 2`；Codex `LIVE_PREFIX_COLS = 2`；nanobuild overlay 卡已用 `BorderType::Rounded`。  
姊妹：`2026-09-11-tui-ux-backlog.md`。本档是 backlog 之外的视觉间距，不替代 transcript chrome / rename / copy 那些能力 spec。

## 1. 目标与非目标

### 目标

- header、transcript、status、cue、toast、输入框、footer、overlay 卡全部离开终端第 0 列和第 `width-1` 列。
- 宽屏左右各空 2 列；窄屏各空 1 列；极窄屏不 inset，以免 1 列布局被吃掉。
- 输入框与 slash / help / resume 卡同一套圆角 `╭╮╰╯`，不再用直角 `┌┐└┘`。
- 换行、header 右对齐 token、User 底、status 行都按 **inset 后的内容宽** 计算，不被右边缘裁掉。

### 非目标

- 不增加上下 `outer_vpad`，不在 transcript 和输入框之间加空行（那是 B 档）。
- 不把模型名 / 权限搬进输入框右侧。
- 不改 User 条对比度、左边条、会话标题、回放钟点、token 变色。
- 不把滚动条画进右 gutter（Grok 那样）。
- 不改权限卡：权限卡仍是左 `┃` 强调条，不是圆角盒。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 作用面 | `stack_screen` 给每一段 `Rect` 同样的 `x` / `width` | 一处改、鼠标 hit / overlay 卡跟着走 |
| 宽屏 pad | `width >= 40` 时左右各 2 | 与现有 `content_width` 的 40 列时间戳门槛一致；Grok/Codex 都是 2 |
| 窄屏 pad | `8 <= width < 40` 时左右各 1 | `20x6` 测试仍能放下圆角输入框 |
| 极窄 | `width < 8` 时 0 | `1x1` / `8x2` 约束测试不能被 pad 挤没 |
| 输入框 | `Borders::ALL` + `BorderType::Rounded` | 与 overlay 卡一致；贴边的直角框是「丑」的第二来源 |
| 换行宽 | `term_width - 2 * pad` | 若仍按满宽 wrap，右 2～4 列会被 Paragraph 裁掉 |
| 权限卡 | 不改形态 | 现有测试明确禁止权限卡用 `╭` |

## 3. 布局

`outer_hpad(width)`：

```text
width >= 40 → 2
width >= 8  → 1
else        → 0
```

`stack_screen` 现为 `Rect::new(0, y, width, h)`，改为：

```text
x = pad
w = width - 2 * pad
Rect::new(x, y, w, h)
```

高度堆叠不变。Normal 模式 overlay 卡仍从 `transcript` 底边向上切，因此自动继承 inset。

画的时候：

- `render_header` / `turn_status.line` / `layout_input` / `scrollback.sync*` / `paint_*` 的宽度参数用 `w`，不用终端全宽。
- 时间戳 `width >= 40` 门槛作用在这份内容宽上：终端 40–43 列不再画钟点；44 列起（内容宽 40）才画。不要再按终端宽预留 `TIMESTAMP_COLS`，否则会溢出 inset。
- 输入框内宽仍是「内容区宽 − 左右边框 1 列」，即 `w - 2`（高度 ≥ 2 时）。
- 全屏先铺 `Color::Reset` 底，gutter 里是空格，不是 User 底、也不是输入框边框。

## 4. 输入框

高度 ≥ 2：

```text
╭──────────────────────────────────────╮
│ ›                                    │
╰──────────────────────────────────────╯
```

左右边框落在 inset 内缘，不再顶窗口圆角。高度 1 的极窄退化路径仍无边框，只画内容。

权限卡继续用 `┃` 强调条，不得改成圆角盒。slash / help / resume / rewind / mcps / skills 卡本来就是圆角，只是整体右移 `pad` 列。

## 5. 测试

- `outer_hpad`：80 → 2，20 → 1，7 → 0。
- `allocate_screen(80, 24)`：header / transcript / input 的 `x == 2` 且 `width == 76`。
- `allocate_screen(20, 6)`：`x == 1` 且 `width == 18`。
- `allocate_screen(1, 1)`：`x == 0`。
- 80×24 画一次：列 0、1 在 header、User 行、输入框顶边都是空格；输入框左上是 `╭`、右上是 `╮`。
- 20×6 无卡：输入框 `x == 1`，左上是 `╭`。
- 权限卡顶左仍是 `┃`，不是 `╭`。
- 现有 `layout_20x6_*`、`status_is_separated_*`、spinner 色、点击输入框聚焦：改为认 `input_area` / 内容区原点，不再假设 `┌` 在列 0。

## 6. README

不改。没有新快捷键或命令。
