# Toast 着色与流式块光标

日期：2026-09-21  
状态：已选定  
范围：两件彼此独立的绘制改动。（1）toast 按调用点 kind 整行上色，并改权限开关文案。（2）Responding 时在活着的 Assistant 正文末尾画一格呼吸块光标。  
参考：今日 `TuiView::draw_at` 把 toast 画成整行 `DIM`；`SessionView::toast(text, duration)`；`permission_toggle_notice` / `permission_cycle_notice` 在 `crates/nanobuild/src/tui/render.rs`；`paint_entry_line` 用 `TuiView.animation_tick` 给工具行做波。  
姊妹 spec：`2026-08-23-session-tui-design.md`（footer 权限词、斜杠 toggle）；`2026-08-26-tui-interaction-and-rendering-design.md`（toast 槽位 / TTL、Assistant 绘制、状态行优先级）；`2026-09-21-tui-footer-permission-color-design.md`（footer 权限词颜色，本文不改 footer）。

不抄：空输入占位、顶栏 token 用量条、彩虹、第二套扫光、新色值、`NO_COLOR`、composer 光标、Thought 行光标、给 toast 加竖条或短词、按文案猜 kind。

## 1. 目标

Toast 不再整行灰：普通紫、失败红、权限金，文案和 TTL 仍由调用点决定。权限开到 always-approve / accept-edits 时，toast 用带 ⚠ 的后果句。

助手正在流出正文时，最后一个格子是 `RUNNING` 色相的呼吸块，动效接到内容上，不扫整段字。

成功标准：

- toast 仍占现在那一行，TTL 不变，不加符号列。
- Info → `BRANCH` `#C4B5FD`；Danger → `FAILED` `#F85149`；Permission → `WRITING` `#E3B341`。
- 权限 ON/OFF/回到 default 用第 4 节那张表；禁止 `auto-approve`。
- 块光标只在可见状态是 `Responding…` 时出现；一个 cell；谷/峰见第 10 节。
- Thought、工具行、composer、历史 Assistant 没有这块光标。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| toast 上色 | 整行一种前景 | 就一行字，没有「旁边要保持安静」的词 |
| kind | 调用处必填 `Info` / `Danger` / `Permission` | 不按文案猜 |
| 权限 toast 色 | 两种权限都是 `WRITING` | kind 是 Permission，不是 footer 那套红/金分词 |
| 权限文案 | ⚠ ON 说后果；✓ OFF / Default | 截图句式；关和回到 default 用 ✓ |
| 斜杠 vs Shift+Tab | 仍走 `permission_toggle_notice` / `permission_cycle_notice` | 只换字符串，路由不动 |
| Dump / NullView | 仍 `system(text, Info\|Error)` | 不新增 `SystemKind` |
| 块光标形状 | 1 列空格，前景+背景同为呼吸色 | 块，不往正文塞 `█` |
| 满宽 | 多一行只放这一格 | 不反色最后一个字 |
| 活标记 | `Assistant.live`，和 Thought 同一套路 | 插格进 scrollback，follow 高度正确 |
| 显隐 | 状态行可见文案是 `Responding…` 才把该格画成块 | compact / 取消 / 等批准时不当成光标 |
| 呼吸时钟 | `TurnStatus::animation_tick`，133ms | 纯 Responding 时 `TuiView.animation_tick` 不加一 |
| 复制 | cursor span 的 `source_range` 为空 | 不进选区 |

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

权限 toast 即使文案是 always-approve，也走 `WRITING`（footer 里那个词仍是 `FAILED`，两套绘制分开）。

## 4. 权限文案

`permission_toggle_notice` / `permission_cycle_notice` 仍返回 `&'static str`。斜杠仍是独立拨开关：关 always-approve 时若 accept-edits 还开着，toast 走 **off**，不是 Default。Shift+Tab 仍按**切到的档**取文案。Dump / NullView 打同一句。

Glyph：⚠ = U+26A0，✓ = U+2713。

| 去向 | 文案 |
| --- | --- |
| always-approve ON | `⚠ Always-approve ON: all tool actions auto-run` |
| accept-edits ON | `⚠ Accept-edits ON: file edits auto-run` |
| always-approve OFF | `✓ Always-approve: off` |
| accept-edits OFF | `✓ Accept-edits: off` |
| 切回 default | `✓ Permission mode: Default` |

`permission_cycle_notice(false, false)` 用 Default 那句，不再是单独一个词 `default`。禁止 `auto-approve`。`/steer` 文案不动，kind 是 Info。

## 5. 调用点分类

kind 写在调用处。`SessionEvent::Notice` 不加协议字段，TUI `apply_event` 一律 Info。

**Permission**（只这几条）：

- `/always-approve`、`/accept-edits` → `permission_toggle_notice`
- Shift+Tab → `permission_cycle_notice`

**Danger**：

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

内容结束后的一格：1 列空格，前景和背景都是呼吸色，无 BOLD。不压时间戳。不扫整段正文。

出现：状态行**可见**文案是 `Responding…`（与 `TurnStatus::visible_line` 同一套优先级：批准 / 取消 / UI 或 shell operation / 跑着的工具都比 activity 高），且该 Assistant `live == true`。

第一个 `TextDelta` 之前没有 Assistant 条目，不画。Thinking、工具、取消、TurnEnded、compact 立刻不再是块（后四种靠可见状态不是 Responding；工具开始还会把 `live` 打成 false）。

## 8. `live` 与插格

`TranscriptEntry::Assistant` 增加 `live: bool`。`append_assistant`：新建和续写都是 `true`。回放 / `replace_items` 一律 `false`。

`finish_assistant` 把最后一条 `live` Assistant 打成 `false`，与 `finish_thought` 一起调用：

- `ToolCallPrepared` / `ToolStarted`
- `ReasoningDelta`（先结束 Assistant，再 `ensure_live_thought`）
- `TurnEnded`

`painted_assistant(text, time, width, live)`：`live == false` 与今日相同。`live == true` 时，在最后一行**内容**后面插入 1 列空格，`SpanRole::StreamingCursor`，`source_range` 为空。行预算与今日相同：有时间戳时内容区是 `content_width(width)`，否则整行 `width`。内容加这一格超出预算则多 `PaintedLine` 只放 cursor。空正文仍画一行只有 cursor。时间戳仍只贴在首行右侧。

## 9. 呼吸

`paint_entry_line` 增加 `status_tick: u64`（`TurnStatus` 的 `animation_tick`，133ms）。工具行仍用原来的 `TuiView.animation_tick`。

增加 `TurnStatus::animation_tick(&self) -> u64` 和 `TurnStatus::streaming_reply_active(&self) -> bool`（可见行会是 `Responding…`）。`visible_transcript_lines` 把这两项传进 `paint_entry_line`。

`streaming_reply_active == false` 时，`StreamingCursor` 当普通空格（默认 FG、无背景）。为 true 时：

```text
CURSOR_PULSE_STEPS = 12
phase    = status_tick % 12
half     = 6
strength = phase <= 6 ? phase : 12 - phase     // tick 0 谷，tick 6 峰
trough   = blend(RUNNING, BACKGROUND, 1/2)     // 每通道 blend_channel(from, to, 1, 2)
peak     = RUNNING #79C0FF
color    = blend_channel(trough, peak, strength, 6)
```

该格 `fg` 与 `bg` 都是 `color`。不另开定时器：Responding 时 `turn_status.animation_active()` 已经让 `needs_frame` 为真。该行若被 scrollback 选中，仍走今日 `highlight_selected_line`（块可以被高亮盖住）。

markdown 源码、composer 光标、Thought 行、工具 `running` 波：不动。历史 / 测试里手写的 `Assistant { … }` 字面量补 `live: false`。

## 10. 测试

### Toast 文案

改现有断言到第 4 节五句，继续禁止 `auto-approve`：

- `render.rs` 里 `permission_toggle_notice` / `permission_cycle_notice`
- `permission_toggle_toasts_in_tui_and_dumps_without_auto_approve`
- `slash_permission_modes_notice_uses_always_approve_not_auto_approve`
- `shift_tab_cycle_notices_land_on_each_mode`

Dump / NullView 仍走 `system`，只换字符串。

### Toast 颜色

`paint_toast`，放在 `paint_footer_*` 旁边，用现成 `assert_fg_only` / `span_containing` / `fg_of_text`：

1. **`paint_toast_info_uses_branch`**：`Copied selection` + Info → 一个 span，`BRANCH`
2. **`paint_toast_danger_uses_failed`**：`rewind cannot be stopped` + Danger → `FAILED`
3. **`paint_toast_permission_uses_writing`**：always-approve ON 原文 + Permission → `WRITING`
4. **`paint_toast_truncated_keeps_kind`**：截断后的权限句仍整段 `WRITING`
5. **`toast_paints_kind_colors`**：三种 kind 各 `toast` 一次再 `draw`，`fg_of_text` 读那一行；`SessionEvent::Notice` 是 `BRANCH`

`toast_renders_when_idle_and_expires_on_tick` 只补 kind 参数，TTL 不动。不逐条测所有调用点。

### 块光标 `live`

6. **`assistant_live_after_text_delta`**：一条 `TextDelta` → `live == true`
7. **`assistant_live_clears_on_turn_ended`**：`TurnEnded` 后 `live == false`
8. **`assistant_live_clears_when_thought_starts`**：正文之后 `ReasoningDelta`，Assistant `live == false`，Thought `live == true`

现有 `text_deltas_merge_then_tool_opens_new_assistant` 补：工具开始后第一条 `live == false`，新段落 `live == true`。

### 块光标插格

9. **`live_assistant_appends_streaming_cursor_span`**：`"Hi"` + `live`，末行最后 span 是 1 列空格、`StreamingCursor`、`source_range` 为空
10. **`finished_assistant_has_no_streaming_cursor`**：`live == false` 零 cursor span
11. **`live_assistant_full_width_wraps_cursor_to_next_line`**：内容恰好满宽，多一行只有 cursor
12. **`live_assistant_cursor_leaves_timestamp`**：宽屏首行仍有 timestamp，cursor 不在时间戳格子里

### 块光标呼吸 / 绘制

13. **`streaming_cursor_pulse_peaks_at_half_period`**：tick 0 谷（`RUNNING` 与 `BACKGROUND` 各半），tick 6 峰 `RUNNING`
14. **`streaming_cursor_paints_while_responding`**：`TextDelta` 后 `draw`，正文末格背景是呼吸色；`TurnEnded` 后那一格不再是块
15. **`thought_does_not_paint_streaming_cursor`**：只有 Thinking 时 transcript 里没有 cursor 块

不测 markdown 每种节点。不测 composer 光标。

## 11. 非目标

- 不改 footer 权限词着色、Shift+Tab 顺序、`permission_label`。
- 不改 toast 槽位、TTL、和 cue 的抢高规则、`allocate_screen`。
- 不改 `/status`、Help、斜杠列表里的 `/always-approve` / `/accept-edits`。
- 不给 toast 加左侧竖条或短词，不按文案猜 kind。
- 不给状态栏、spinner、输入盒边框再加一套扫光。
- 不给 Thought / 工具输出 / composer 加块光标。
- 不新增 theme 色值，不读 `NO_COLOR`，不另开动画定时器。
