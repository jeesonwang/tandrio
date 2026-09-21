# 状态行：同色相亮带扫过活动文案

日期：2026-09-21  
状态：已选定  
范围：对话框上方那一行 `TurnStatus` 的 **活动文案着色**。布局、文案、转圈阶段色、右侧耗时 / token / `Ctrl+C stop` 都不动。  
参考：今日 `crates/nanobuild/src/tui/turn_status.rs`（转圈按状态着色，文案整段 `DIM`；权限菱形 `pulse_color`；133ms `advance`）。  
姊妹 spec：`2026-08-26-tui-interaction-and-rendering-design.md` §3.3（优先级、文案、右侧信息、窄宽度丢弃顺序）。本文只覆盖 **文案怎么上色**；优先级和文案仍以姊妹文为准。

不抄：彩虹色相轮转、两行 `Working` + `└` 结构、给转圈也加亮带、动画开关、`NO_COLOR` 分支、新的刷新定时器。

## 1. 目标

回合进行中，状态行活动文案用 **与左边转圈同一色相** 的亮带从左扫到右：扫到的字更亮，两侧更暗。一眼仍能分出思考 / 回答 / 跑工具，同时文案在动。

成功标准：

- 仍是一行：`⠋ Thinking…          3.2s  ⇣12K  Ctrl+C stop`。
- 转圈（或等批准的 `◆`）颜色与今日相同。
- 活动文案不再整段 `DIM`；每个可见字符的前景在该状态 `accent` 与更暗的同色相之间，亮带约 2 秒从左扫到右。
- 右侧耗时 / token / `Ctrl+C stop` 仍是 `DIM`。
- 所有会画出状态行的状态都扫，包括取消、等批准、压缩、回退、加载 / 清空。
- 空闲仍无状态行。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 布局 | 保持一行 | 只改着色 |
| 转圈 | 今日阶段色，不加亮带 | 阶段仍靠转圈认 |
| 文案 | 与转圈同一 `accent`，只变动亮度 | 截图是单色亮带，不是彩虹 |
| 哪些状态 | 凡是 `line()` 能画出的都扫 | 含取消 / 等批准 / 压缩 / 回退 / 加载 |
| 等批准 | 转圈继续 `pulse_color(BRANCH)`；文案用未脉冲的 `BRANCH` 做亮带 | 两种动效同一紫，不把脉冲色带进亮带 |
| 等待响应 | `accent` 仍是 `DIM`，灰亮度带 | 不改今日转圈色 |
| 刷新 | 现有 `STATUS_ANIMATION_INTERVAL`（133ms）和 `animation_tick` | 不另开定时器 |
| 周期 | 15 tick ≈ 2.0s 扫一圈 | 与现有帧率对齐 |
| tick 0 | 亮带中心在文案左缘 | 活动切换归零后从左边重新开始 |
| 开关 | 无 | 不做配置、不读 `NO_COLOR` |

## 3. 色相表

`accent` 就是今日给转圈用的那组 RGB（等批准除外，见上表）。实现时 `VisibleLine` 增加 `accent: (u8, u8, u8)`；`color` 仍只给转圈用。

| 可见状态 | `accent` | 转圈 `color` |
| --- | --- | --- |
| `Waiting for approval…` | `BRANCH` `#C4B5FD` | `pulse_color(tick, BRANCH)`，字形 `◆` |
| `Cancelling…` | `FAILED` `#F85149` | 满 `FAILED` |
| `Loading session…` | `BRANCH` `#C4B5FD` | 满 `BRANCH` |
| `Clearing session…` | `WRITING` `#E3B341` | 满 `WRITING` |
| `Compacting…` | `BRANCH` `#C4B5FD` | 满 `BRANCH` |
| `Rewinding…` | `RETRYING` `#F0A45D` | 满 `RETRYING` |
| `Running {subject}…` | `OK` `#7EE787` | 满 `OK` |
| `Waiting for response…` | `DIM` `#6A6A6A` | 满 `DIM` |
| `Thinking…` | `BRANCH` `#C4B5FD` | 满 `BRANCH` |
| `Responding…` | `RUNNING` `#79C0FF` | 满 `RUNNING` |
| `Writing file…` / `Writing edit…` / `Writing command…` / `Preparing …` | `WRITING` `#E3B341` | 满 `WRITING` |
| `Retrying (attempt N)…` | `RETRYING` `#F0A45D` | 满 `RETRYING` |

转圈 span 仍 `BOLD`。文案 span 不加 `BOLD`，亮度只靠 RGB。

## 4. 亮带

只改 `TurnStatus::line()`：截断、拼右侧、丢弃顺序与今日相同。灰色整段文案换成 `sweep_spans(&truncated_label, accent, animation_tick)`。

### 4.1 几何

列宽与 `truncate_cols` 相同：按 `chars()` + `UnicodeWidthChar`，全角算 2 列。先截断再扫，只给画出来的字上色。

空文案：返回空 `Vec<Span>`，不要一个空 span。

```text
half_width = max(3.0, 0.1 * label_width)
period     = label_width + 2 * half_width
t          = (animation_tick % 15) as f64 / 15.0   // 实数除法；整数除法会让 t 恒为 0
pos        = t * period                            // tick 0 → 0，中心在左缘
```

`label_width`、每个字的中心都用列宽。字 `i` 的中心 = 该字起始列 + 该字列宽 / 2。

```text
dist      = min(1.0, abs(center - pos) / half_width)
intensity = 0.5 * (1.0 + cos(π * dist))    // 中心 1，半宽以外 0
```

15 tick 一圈后 `pos` 走到 `label_width + 2*half_width`（已经离开右缘），下一圈从左缘再进。

### 4.2 颜色

背景锚点 `BACKGROUND` `#030304`。

```text
trough = blend(accent, BACKGROUND, 0.5)   // 每通道 50% 混向背景，同色相更暗
rgb    = blend(trough, accent, intensity) // intensity 0 → trough，1 → 满 accent
```

`blend` 与今日 `blend_channel` 同方向：`from * (1-t) + to * t`。测试里可用分母 256 的整数插值，避免浮点抖动。

因此每个文案 span 的 RGB 都落在 `trough`—`accent` 线段上，不会出现第二种色相。

`Waiting for response…` 的 `accent` 是 `DIM`，亮带是灰的，对比弱于思考紫 / 工具绿，这是刻意保留今日转圈色，不另给等待状态换彩色。

## 5. 动画与边界

- `TurnStatus::advance`、`STATUS_ANIMATION_INTERVAL`、`animation_active` 不变。
- 今日在换 activity / operation / 取消 / 权限时已经把 `animation_tick` 归零；亮带因此从左缘重新开始。
- 等批准：转圈继续呼吸闪；文案亮带用满 `BRANCH` 作峰值，不用当前脉冲值。
- 右侧 `format!("{}{right}", pad)` 仍整段 `DIM`。
- 窄宽度：仍先丢 `Ctrl+C stop`、再 token、再耗时，再截断左侧文案；spinner 永远保留。
- 空闲、无 UI operation：`line()` 仍是 `None`，不扫。
- 不做 reduced-motion 开关；headless 测试按 `Color::Rgb` 断言，不探测终端 truecolor。

## 6. 架构

只动 TUI 绘制，文件是 `crates/nanobuild/src/tui/turn_status.rs`。

- `VisibleLine` 增加 `accent: (u8, u8, u8)`。
- 新增 `sweep_spans(text, accent, tick) -> Vec<Span<'static>>`，`line()` 在转圈 span 之后 `extend` 它。
- 不改 `SessionEvent`、actor、`allocate_screen`、队列列表、footer。

`line_text` 一类把 spans 拼成字符串的测试保持有效：拆成逐字 span 后拼起来仍是原来的句子。

## 7. 测试

放在 `turn_status.rs` 的 `#[cfg(test)]`。现有用 `line_text` / 转圈 `fg` / 窄宽度丢弃的测试不改断言。

新增：

1. **`sweep_spans` tick 0**：文案用 `Thinking…`（≥8 列）、`BRANCH`、tick 0。第一个字的 RGB 比最后一个字更接近满 `accent`（左缘是亮带中心）。所有 span 的 RGB 都在 `trough`—`accent` 线段上。
2. **亮带右移**：同一 `Thinking…` tick 0 与 tick 7（半圈）。最接近满 `accent` 的 **列** 下标变大。
3. **`line()` 转圈与右侧不变**：`Thinking…` 行第一个 span（转圈）`fg == rgb(BRANCH)` 且 `BOLD`；含 `Ctrl+C stop` 的 span `fg == rgb(DIM)`。文案各 span 不是整段同一个 `DIM`。
4. **取消用 `FAILED`**：`Cancelling…` 转圈满 `FAILED`；文案 span 落在 `FAILED` 的 trough—accent 线段上。
5. **等批准**：字形 `◆`，转圈 `fg == pulse_color(tick, BRANCH)`；文案 span 落在未脉冲 `BRANCH` 的 trough—accent 线段上（峰值可以是满 `BRANCH`，不是当前脉冲色）。
6. **先截断再扫**：宽度只够 spinner + 几个字时，拼出来的整行文案（所有 span 相连）里，活动句子等于 `truncate_cols` 的结果；**文案** span 个数（去掉转圈和右侧）等于截断后的 `chars().count()`。
7. **空文案**：`sweep_spans("", _, _)` 为空 vec。
8. **全角列宽**：两个全角字、tick 0：左字比右字更接近满 `accent`（按 2 列中心算，不要按 char 下标把亮带放到错误位置）。

`app.rs` 里对 spinner 格子 `fg` 的测试（压缩 `BRANCH`、清空 `WRITING`、回退 `RETRYING`）继续有效，因为 `content_x` 仍是转圈。

## 8. 非目标

- 不改状态文案、优先级、耗时时钟、`Ctrl+C stop` 何时出现。
- 不改 transcript 工具卡菱形 / 蓝波纹（那是另一条状态通道）。
- 不改队列列表、composer、footer。
- 不引入彩虹、不给整句单色轮转、不做配置项。
