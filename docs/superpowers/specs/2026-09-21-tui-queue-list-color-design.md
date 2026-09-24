# 队列列表：正文近白、状态旁注金色

日期：2026-09-21  
状态：已选定  
范围：输入框上方轻量队列列表的 **条目前景色**，以及行尾画哪些旁注。布局、抢键、FIFO、lease、`QueuedKind`、preview 文案、Send now / `e` 语义都不动。  
参考：今日 `crates/nanobuild/src/tui/overlays/queue.rs` `render_list` / `row_detail`（preview 与旁注一律 `DIM`，preview 斜体；`QueuedKind::Skill` 画 `skill`）。`plain_selection_row_with_detail` 在 `tui/card.rs`（label 默认 `BRANCH`，queue 绘制时覆盖）。  
姊妹 spec：`2026-09-20-queue-inline-list-design.md`（列表结构、`↳`、hint、Focused `SLASH_SEL` 底）；`2026-09-11-tui-queue-pane-design.md`（`e`/`d`/Send now）；`2026-09-21-queue-edit-in-place-design.md`（`editing` 盖过其它旁注）；`2026-09-19-follow-up-queue-steer-design.md`（`steer` / `steering`、Skill 请求仍走 `TurnRequest::Skill`）。本文覆盖 **字怎么上色、还画不画 `skill`**。结构与按键仍以姊妹文为准。

不抄：正文整行 `BRANCH` 紫、给 `↳` / 标题 / hint 换色、新 theme 色值、队列行扫光、给 `QueuedKind` 改语义。

修订：正文、旁注和选中底改由 `queue_palette(theme)` 提供。标题改为上边框上的 `≡ Queue {n} queued`，不再用白色的 `Queued follow-up inputs` 和圆点。见 `2026-09-24-tui-queue-card-design.md`。旁注集合、斜体正文、不画 `skill` 仍以本文为准。

## 1. 目标

Unfocused 列表里的排队正文要和标题一样能读。行尾只标 **这条现在怎样**（注入、正在改），用现成金色。Skill 是请求类型，正文已是 `original_input`（多为 `/skill …` 或技能 slash），列表不再画 `skill`。

成功标准：

- 标题仍是 `•` DIM + `Queued follow-up inputs` FG。
- `↳` 与 `↑ to review` 仍是 DIM。
- preview 斜体、前景 `FG` `#E6E6E6`。
- 旁注只有 `steer` / `steering` / `editing`，正体、前景 `WRITING` `#E3B341`。
- `QueuedKind::Skill` 且未注入、未在编辑：行尾无旁注。
- Focused 选中行仍铺 `SLASH_SEL` 底，前景按上表。
- actor 里 Skill 行仍是 Skill；`e` 保存仍只改 `original_input`。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 正文色 | `FG` `#E6E6E6`，斜体保留 | 和标题同一近白，对比够读；斜体表示还没进 transcript |
| 正文不上色相 | 不用 `BRANCH` | 状态条 Thinking 已扫紫，选中行已是紫底 |
| 旁注集合 | `steer` / `steering` / `editing` | 这三项是队列状态 |
| 旁注色 | `WRITING` `#E3B341`，正体 | 与 footer `accept-edits` 同一金；和斜体正文分开 |
| `skill` 旁注 | 不画 | 与 `/skill review` 正文重复；不是状态 |
| Skill 请求 | `QueuedKind` 与执行路径不动 | 只改 TUI 画什么 |
| 覆盖顺序 | `editing` > `steering` > `steer` | 与今日 `row_detail` 前三支相同，删掉 skill 支 |
| 选中 | 仍 `SLASH_SEL` 底 | 只改前景，不改聚焦 chrome |
| helper | `plain_selection_row_with_detail` 仍负责截断；颜色在 `render_list` 覆盖 | model 叠层继续用 helper 自带的 `BRANCH` |

## 3. 绘制

`render_list` 仍输出：1 行标题 + 条目 + Unfocused 时 1 行 hint。每条条目仍是 `  ↳ {preview}[ {detail}]`。

| 片段 | 文案 | 样式 |
| --- | --- | --- |
| 标题圆点 | `• ` | DIM |
| 标题 | `Queued follow-up inputs` | FG |
| 前缀 | `  ↳ ` | DIM，正体 |
| preview | `QueuedPromptView.preview` | FG + italic |
| 旁注 | ` steer` / ` steering` / ` editing`（含 helper 加的前导空格） | WRITING，正体 |
| hint | `    ↑ to review` | DIM。仅 Unfocused |

Focused：同一套前景；选中行每个 span 加 `SLASH_SEL` 底；不画 hint。Unfocused 仍不画选中底。

旁注优先级（`row_detail`）：

1. 正在编辑该 `prompt_id` → `editing`
2. 否则 `leased` → `steering`
3. 否则 `inject` → `steer`
4. 否则无旁注（含 `QueuedKind::Skill`）

例：

```
• Queued follow-up inputs          • DIM，标题 FG
  ↳ 继续                            ↳ DIM，正文 FG 斜体
  ↳ 夏季
  ↳ 记
    ↑ to review                     DIM
```

有状态时：

```
  ↳ 继续                 steer      正文 FG 斜体，steer WRITING 正体
  ↳ 夏季                 editing
  ↳ /skill review                   Skill 行无旁注；正文可以含 “skill” 这个词
```

`/skill review` 这一行的 preview span 是整段 `/skill review`，不要拆出一个 trim 后等于 `skill` 的旁注 span。

## 4. 实现

文件：`crates/nanobuild/src/tui/overlays/queue.rs`。

`row_detail` 去掉 `QueuedKind::Skill` 分支，返回 `""`。

`render_list` 仍用 `plain_selection_row_with_detail` 做宽度截断（preview 与旁注同一套预算）。随后覆盖颜色：

- 前缀 span：`DIM`
- body 第 0 个 span（preview）：`FG` + `ITALIC`
- 若有第 1 个 span（旁注）：`WRITING`，不加 `ITALIC`
- 最后若 `focused && idx == selected`：现有逻辑给该行所有 span 加 `SLASH_SEL` 底，不要改回 `DIM`

`card.rs` 的 helper 默认 `BRANCH` 留给 model 等叠层，queue 不要改 helper。

## 5. 测试

现有结构测试保持文案断言：`render_list_unfocused_has_header_arrow_hint_no_selection_bg`、`render_list_focused_drops_hint_and_paints_selected_bg`、`render_list_steer_suffix_is_not_italic`。

改断言：

- `queue_row_leased_badge_is_steering` / `queue_row_inject_badge_is_steer_over_skill`：preview 仍是 `alpha`。leased 行文本含 `steering`；inject 行文本含 `steer`，且不含 `steering`（保留现有这条否定）。两条都改为：没有任何 span 的 `content.trim() == "skill"`。不要写 `text.contains("skill")`，也不要把它当成正向断言。preview 不含该词时，行里本来就没有 `skill`。

保持现有断言，不要改：

- `render_list_editing_suffix_covers_skill`：preview 已是 `/skill review`，`editing_id` 命中。源码已经断言行里有 `editing`，且没有任何 span 的 `content.trim() == "skill"`。整行文本含有单词 `skill`（来自 preview）。不要改成 `!text.contains("skill")`。

新增（`queue.rs` 单测，画 `Line`，对 span 读 `fg` / `add_modifier` / `bg`）：

1. **`render_list_preview_uses_fg_italic`**：普通 Prompt `"继续"`。preview span `fg == FG` 且带 `ITALIC`；前缀 `↳` 为 `DIM`、无 `ITALIC`；hint 为 `DIM`。
2. **`render_list_steer_suffix_uses_writing`**：`inject`。含 `steer` 的 span `fg == WRITING`、无 `ITALIC`；preview 仍 `FG` + `ITALIC`。
3. **`render_list_steering_and_editing_use_writing`**：两次 `render_list`，不要在同一次绘制里同时要求看到 `steering` 和 `editing`。第一次只有 `leased`（可同时 `inject`）：旁注 span `content.trim() == "steering"`，`style.fg == Some(rgb(WRITING))`，无 `ITALIC`。第二次 `editing_id` 命中，且该行同时 `leased` 或 `inject`：旁注 span `content.trim() == "editing"`，`style.fg == Some(rgb(WRITING))`，无 `ITALIC`；该行没有任何 span 的 `content.trim()` 等于 `steering` 或 `steer`。
4. **`render_list_skill_kind_has_no_skill_suffix`**：`QueuedKind::Skill`、preview `/skill review`、未 inject、未编辑。行文本含 `/skill review`；没有任何 span 的 `content.trim() == "skill"`；只有 preview 一个 body span。
5. **`render_list_focused_selected_keeps_fg_on_slash_sel`**：Focused 选中普通行。preview 仍 `FG` + `ITALIC`，且 `bg == SLASH_SEL`。

不测 actor Skill 执行、不测 Send now。

## 6. 非目标

- 不改 `allocate_stacked_screen`、列表高度、滚动、抢键、footer `queued N`。
- 不改 `QueuedKind`、`TurnRequest::Skill`、`original_input`、注入走原文。
- 不给正文涂 `BRANCH` / `TOOL_OUTPUT`，不给旁注涂紫。
- 不新增 theme 色值，不读 `NO_COLOR`。
- 不给队列行做扫光或呼吸。
- 不改 slash / model 叠层里 `plain_selection_row_with_detail` 的 `BRANCH`。
