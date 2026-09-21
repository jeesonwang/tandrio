# Toast 着色与流式块光标

日期：2026-09-21  
状态：已选定  
范围：两件彼此独立的绘制改动。（1）toast 按调用点 kind 整行上色，并改权限开关文案。（2）Responding 时在活着的 Assistant 正文末尾画一格呼吸块光标。  
参考：今日 `TuiView::draw_at` 把 toast 画成整行 `DIM`；`SessionView::toast(text, duration)`；`permission_toggle_notice` / `permission_cycle_notice` 在 `crates/nanobuild/src/tui/render.rs`；`paint_entry_line` 用 `TuiView.animation_tick` 给工具行做波。  
姊妹 spec：`2026-08-23-session-tui-design.md`（footer 权限词、斜杠 toggle）；`2026-08-26-tui-interaction-and-rendering-design.md`（toast 槽位 / TTL、Assistant 绘制、状态行优先级）；`2026-09-21-tui-footer-permission-color-design.md`（footer 权限词颜色，本文不改 footer）。

不抄：空输入占位、顶栏 token 用量条、彩虹、第二套扫光、新色值、`NO_COLOR`、composer 光标、Thought 行光标、给 toast 加竖条或短词、按文案猜 kind、为光标多长一行。

## 1. 目标

Toast 不再整行灰：普通紫、失败红、权限金。文案和 TTL 仍由调用点决定。权限开到 always-approve / accept-edits 时，toast 用带 ⚠ 的后果句；关掉或回到 default 用 ✓，颜色回到普通 Info 紫。

助手正在流出正文时，行尾有一格同色相、比较轻的呼吸，动效接到内容上，不扫整段字，也不多出一行。

成功标准：

- toast 仍占现在那一行，TTL 不变，不加符号列。
- Info → `BRANCH` `#C4B5FD`；Danger → `FAILED` `#F85149`；Permission → `WRITING` `#E3B341`。
- 权限 ON/OFF/回到 default 用第 4 节那张表（文案 + kind）；禁止 `auto-approve`。
- 块光标只在可见状态是 `Responding…` 时出现；有空位占一格背景，满宽只改最后一个字的前景；谷/峰见第 9 节。
- Thought、工具行、composer、历史 Assistant 没有这块光标。
- live 从 true 变 false 时，Assistant 的 PaintedLine 行数不因此少一行。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| toast 上色 | 整行一种前景 | 就一行字，没有「旁边要保持安静」的词 |
| kind | 调用处必填 `Info` / `Danger` / `Permission` | 不按文案猜 |
| 权限 toast 色 | ON 跟 footer：always-approve `FAILED`，accept-edits `WRITING`；OFF / Default 走 `Info` | ✓ 是恢复正常；ON 的红/金和 footer 同一套 |
| 权限文案 | ⚠ ON 说后果；✓ OFF / Default | 截图句式；关和回到 default 用 ✓ |
| 斜杠 vs Shift+Tab | 仍走 `permission_toggle_notice` / `permission_cycle_notice` | 只换字符串和 kind，路由不动 |
| Dump / NullView | 仍 `system(text, Info\|Error)` | 不新增 `SystemKind` |
| 块光标形状 | 有空位：1 列空格只涂背景；满宽：最后一个字只改前景 | 整格填满 `#79C0FF` 比正文重 |
| 满宽 | 不另起一行 | 回答结束抽掉一行会跳 |
| 折行宽度 | 始终今日的 `width` / `content_width` | 不把 live 折成 `width-1`，避免整段重排 |
| 活标记 | `Assistant.live`，和 Thought 同一套路 | 只给正在流的那条插 cursor / 尾字 |
| 显隐 | 状态行可见文案是 `Responding…` 才呼吸 | compact / 取消 / 等批准时不当成光标 |
| 呼吸时钟 | `TurnStatus::animation_tick`，133ms，15 tick 余弦 | 和状态栏同一时钟；去掉 6 级三角台阶 |
| 复制 | 空格 cursor 的 `source_range` 为空；尾字保留原 range | 空格不进选区，满宽那个字仍能复制 |

---

# A. Toast

## 3. 颜色

`ToastKind` 与 `SystemKind` 放在一起（`crates/nanobuild/src/ui/snapshots.rs`），`Clone + Copy + Eq`。

| kind | 前景 |
| --- | --- |
| `Info` | `BRANCH` `#C4B5FD` |
| `Danger` | `FAILED` `#F85149` |
| `Permission` | `WRITING` `#E3B341` |

整行一个 span。不加 `BOLD`、不加背景、不新增 theme 色值。截断后的省略号同一色。

## 4. 权限文案与 kind

`permission_toggle_notice` / `permission_cycle_notice` 仍返回 `&'static str`。同文件增加 `permission_toggle_kind` / `permission_cycle_kind`，返回 `ToastKind`。文案只在 notice 里写一次；kind 函数按同一组 `(always_approve, on)` / `(bypass, accept_edits)` 分支。调用处两个一起传给 `ephemeral_info`。

斜杠仍是独立拨开关：关 always-approve 时若 accept-edits 还开着，toast 走 **off**，不是 Default。Shift+Tab 仍按**切到的档**取文案和 kind。Dump / NullView 打同一句，不把 kind 映射进 `SystemKind`（权限 ON 的 Dump 仍 `system(..., Info)`，和今日 ephemeral dump 一样）。

Glyph：⚠ = U+26A0，✓ = U+2713。

| 去向 | 文案 | kind | 前景 |
| --- | --- | --- | --- |
| always-approve ON | `⚠ Always-approve ON: all tool actions auto-run` | `Danger` | `FAILED` |
| accept-edits ON | `⚠ Accept-edits ON: file edits auto-run` | `Permission` | `WRITING` |
| always-approve OFF | `✓ Always-approve: off` | `Info` | `BRANCH` |
| accept-edits OFF | `✓ Accept-edits: off` | `Info` | `BRANCH` |
| 切回 default | `✓ Permission mode: Default` | `Info` | `BRANCH` |

`permission_cycle_notice(false, false)` 用 Default 那句，不再是单独一个词 `default`。禁止 `auto-approve`。`/steer` 文案不动，kind 是 Info。

## 5. 调用点分类

kind 写在调用处。`SessionEvent::Notice` 不加协议字段，TUI `apply_event` 一律 Info。

**权限开关**（kind 按第 4 节，不是一律 Permission）：

- `/always-approve`、`/accept-edits` → `permission_toggle_notice` + `permission_toggle_kind`
- Shift+Tab → `permission_cycle_notice` + `permission_cycle_kind`

**Danger**（其余失败 / 挡住）：

- `session operation in progress`、`delete already in progress`、`rewind cannot be stopped`
- 剪贴板 `Clipboard unavailable` / `Clipboard timeout`
- `model_notice`（unknown model、busy、config 报错、duplicate id 等）
- `notify_user(..., SystemKind::Error)`：busy、mcp/skills 失败、skill preview 失败、无 config 路径

**Info**：其余现有 toast，包括：

- Esc 二次确认、`Copied selection` / `Copied assistant reply`（及块复制成功文案）、`file list truncated`
- `session deleted`、`already on this session`、`queue empty`、`renamed`、`title reset`、`rewound`
- `replaced draft`、`queued prompt is no longer in the queue`、`no assistant reply to copy`
- `/steer` on/off、mcp reconnect / skills reload 的进行与完成
- `SessionEvent::Notice`（`skipped binary/too large/denied`、`queued prompt was steered before the edit could be saved`）
- 权限 OFF / 切回 Default（见第 4 节）

`notify_user`：`SystemKind::Error` → `Danger`，`Info` → `Info`。权限不走这条默认 Info，走带 kind 的 `ephemeral_info`。

## 6. 绘制

```rust
fn toast(&mut self, text: &str, duration: Duration, kind: ToastKind);
```

kind 必填，trait 无默认。所有实现一起改：`TuiView`、`NullView`、`RecordingView`、`ModelProbe`、`CaptureView`。测试 double 仍只记录 `text`（现有断言比字符串）。

`Toast { text, until, kind }`。

```rust
fn paint_toast(text: &str, kind: ToastKind) -> Line<'static>
```

放在 `app.rs`，与 `paint_header` / `paint_footer` 同级。一个 span，前景按第 3 节。`draw_at`：

```rust
paint_toast(&truncate_cols(&toast.text, width), toast.kind)
```

layout、TTL、和 cue 叠放、Esc 二次确认只比对 `toast.text`：全部不动。

`ephemeral_info(view, text, kind)`。`model_notice` 固定 Danger。

---

# B. 流式块光标

## 7. 外观

出现：状态行**可见**文案是 `Responding…`（与 `TurnStatus::visible_line` 同一套优先级：批准 / 取消 / UI 或 shell operation / 跑着的工具都比 activity 高），且该 Assistant `live == true`。

两种画法，**都不另起一行**：

1. 最后一行内容宽度 **小于** 行预算：在内容后插 1 列空格，只涂呼吸 **背景**，前景仍是今日正文 `FG`（不反色、不填满 `#79C0FF`）。
2. 最后一行内容宽度 **等于** 行预算：不插格、不换行；把最后一个 grapheme 拆成独立 span，只改它的 **前景** 做同色相呼吸，背景不动。

不压时间戳。不扫整段正文。不加 `BOLD`。不往正文塞 `█` / `▂`。

第一个 `TextDelta` 之前没有 Assistant 条目，不画。Thinking、工具、取消、TurnEnded、compact 立刻不再呼吸（后四种靠可见状态不是 Responding；工具开始还会把 `live` 打成 false）。空正文（只有 live、还没有字）走画法 1，一行只有那一格背景。

## 8. `live` 与插格

`TranscriptEntry::Assistant` 增加 `live: bool`。`append_assistant`：新建和续写都是 `true`。回放 / `replace_items` 一律 `false`。

`finish_assistant` 把最后一条 `live` Assistant 打成 `false`，与 `finish_thought` 一起调用：

- `ToolCallPrepared` / `ToolStarted`
- `ReasoningDelta`（先结束 Assistant，再 `ensure_live_thought`）
- `TurnEnded`

`painted_assistant(text, time, width, live)`：`live == false` 与今日相同。`live == true` 时，行预算与今日相同（有时间戳时内容区 `content_width(width)`，否则整行 `width`），**不**改成 `width-1`。

- 末行内容宽 `<` 预算：追加 1 列空格，`SpanRole::StreamingCursor`，`source_range` 为空。
- 末行内容宽 `==` 预算：把末行最后一个 grapheme 拆到自己的 span，`SpanRole::StreamingTail`，**保留**原来的 `source_range`。PaintedLine 条数与 `live == false` 时相同。
- 空正文：一行只有 `StreamingCursor`。

时间戳仍只贴在首行右侧。cursor / tail 都在内容区里，不进时间戳格子。

## 9. 呼吸

`paint_entry_line` 增加 `status_tick: u64`（`TurnStatus` 的 `animation_tick`，133ms）。工具行仍用原来的 `TuiView.animation_tick`。

增加 `TurnStatus::animation_tick(&self) -> u64` 和 `TurnStatus::streaming_reply_active(&self) -> bool`（可见行会是 `Responding…`）。`visible_transcript_lines` 把这两项传进 `paint_entry_line`。

`streaming_reply_active == false` 时：`StreamingCursor` 当普通空格（`FG`、无背景）；`StreamingTail` 当普通正文（今日 `FG`、无额外背景）。

为 true 时，15 tick 一圈，余弦，tick 0 在谷（activity 切到 Responding 时 `animation_tick` 归零，避免闪峰）：

```text
t         = (status_tick % 15) as f64 / 15.0          // 实数除法
intensity = 0.5 * (1.0 - (2π t).cos())               // tick 0 → 0，tick 7.5 → 1
trough_bg = blend_channel(BACKGROUND, RUNNING, 15, 100)  // 15% 指向 RUNNING
peak_bg   = blend_channel(BACKGROUND, RUNNING, 55, 100)  // 55% 指向 RUNNING
color     = blend_channel(trough_bg, peak_bg, round(intensity * 256), 256)
```

`blend_channel` 与状态栏亮带相同：`((from * (den - num) + to * num) / den)`。

- `StreamingCursor`：`bg = color`，`fg = FG` `#E6E6E6`。
- `StreamingTail`：`fg = blend_channel(FG, peak_bg, round(intensity * 256), 256)`，背景不动。谷是正文灰，峰是 55% 的 `RUNNING`，字始终可读。

不另开定时器：Responding 时 `turn_status.animation_active()` 已经让 `needs_frame` 为真。该行若被 scrollback 选中，仍走今日 `highlight_selected_line`（块可以被高亮盖住）。

markdown 源码、composer 光标、Thought 行、工具 `running` 波：不动。历史 / 测试里手写的 `Assistant { … }` 字面量补 `live: false`。

## 10. 测试

### Toast 文案

改现有断言到第 4 节五句，继续禁止 `auto-approve`：

- `render.rs` 里 `permission_toggle_notice` / `permission_cycle_notice`（及对应 kind）
- `permission_toggle_toasts_in_tui_and_dumps_without_auto_approve`
- `slash_permission_modes_notice_uses_always_approve_not_auto_approve`
- `shift_tab_cycle_notices_land_on_each_mode`

Dump / NullView 仍走 `system`，只换字符串。

### Toast 颜色

`paint_toast`，放在 `paint_footer_*` 旁边，用现成 `assert_fg_only` / `span_containing` / `fg_of_text`：

1. **`paint_toast_info_uses_branch`**：`Copied selection` + Info → 一个 span，`BRANCH`
2. **`paint_toast_danger_uses_failed`**：`rewind cannot be stopped` + Danger → `FAILED`
3. **`paint_toast_always_approve_on_uses_failed`**：always-approve ON 原文 + Danger → `FAILED`
4. **`paint_toast_accept_edits_on_uses_writing`**：accept-edits ON 原文 + Permission → `WRITING`
5. **`paint_toast_permission_off_uses_branch`**：`✓ Always-approve: off` + Info → `BRANCH`
6. **`paint_toast_truncated_keeps_kind`**：截断后的 always-approve ON 仍整段 `FAILED`
7. **`toast_paints_kind_colors`**：三种 kind 各 `toast` 一次再 `draw`，`fg_of_text` 读那一行；`SessionEvent::Notice` 是 `BRANCH`；always-approve ON 是 `FAILED`，OFF 是 `BRANCH`

`toast_renders_when_idle_and_expires_on_tick` 只补 kind 参数，TTL 不动。不逐条测所有调用点。

### 块光标 `live`

8. **`assistant_live_after_text_delta`**：一条 `TextDelta` → `live == true`
9. **`assistant_live_clears_on_turn_ended`**：`TurnEnded` 后 `live == false`
10. **`assistant_live_clears_when_thought_starts`**：正文之后 `ReasoningDelta`，Assistant `live == false`，Thought `live == true`

现有 `text_deltas_merge_then_tool_opens_new_assistant` 补：工具开始后第一条 `live == false`，新段落 `live == true`。

### 块光标插格

11. **`live_assistant_appends_streaming_cursor_span`**：`"Hi"` + `live`，末行最后 span 是 1 列空格、`StreamingCursor`、`source_range` 为空；行数与 `live == false` 相同（末行只是多了一格）
12. **`finished_assistant_has_no_streaming_cursor`**：`live == false` 既无 `StreamingCursor` 也无 `StreamingTail`
13. **`live_assistant_full_width_pulses_last_grapheme`**：内容恰好满宽，行数与 `live == false` **相同**，没有多一行；最后一个 grapheme 是 `StreamingTail` 且 `source_range` 仍在
14. **`live_assistant_cursor_leaves_timestamp`**：宽屏首行仍有 timestamp，cursor / tail 不在时间戳格子里

### 块光标呼吸 / 绘制

15. **`streaming_cursor_pulse_peaks_at_half_period`**：tick 0 谷（`BACKGROUND`→`RUNNING` 15%）；tick 8 接近峰（55% 混合）。用公式算期望 RGB，允许整数 rounding
16. **`streaming_cursor_paints_while_responding`**：`TextDelta` `"Hi"` 后 `draw`，`i` 后面那一格背景是呼吸色、前景是 `FG`；`TurnEnded` 后那一格不再涂背景
17. **`thought_does_not_paint_streaming_cursor`**：只有 Thinking 时 transcript 里没有 cursor 块 / tail

不测 markdown 每种节点。不测 composer 光标。

## 11. 非目标

- 不改 footer 权限词着色、Shift+Tab 顺序、`permission_label`。
- 不改 toast 槽位、TTL、和 cue 的抢高规则、`allocate_screen`。
- 不改 `/status`、Help、斜杠列表里的 `/always-approve` / `/accept-edits`。
- 不给 toast 加左侧竖条或短词，不按文案猜 kind。
- 不给状态栏、spinner、输入盒边框再加一套扫光。
- 不给 Thought / 工具输出 / composer 加块光标。
- 不为光标多长一行，不把 live 折行宽度改成 `width-1`。
- 不新增 theme 色值，不读 `NO_COLOR`，不另开动画定时器。
