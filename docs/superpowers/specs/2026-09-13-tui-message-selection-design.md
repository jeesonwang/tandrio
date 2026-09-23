# TUI User / Assistant 选中

日期：2026-09-13  
状态：选中模型已落地；chrome 对齐 Grok `SelectionBox`：正文 `│`，角在上一行/下一行 gutter。内容滚出保持实线 `│`，不画 `┆`。  
范围：scrollback 焦点下可选中普通 User、Assistant；选中时在左右 inset 画整段框（`┌┐│└┘`）。内容滚出 viewport 时竖边保持 `│`，不画虚线。  
参考：Grok Build `SelectionBox`（`scrollback/selection.rs`）：边在 `inner_area` 左右，角在内容上一行 / 下一行，无 `─`；`SystemMessageBlock::is_selectable == false`；`SessionEvent::TurnCompleted`（`Worked for …`）非 recap 不可导航。  
修订：`2026-08-26-tui-interaction-and-rendering-design.md` §5.1「Tool/Thought 以外的条目本次不可选择」；§5.2 `[`/`]` 只滚到 User 首行、不选中。用户 Skill 在 TUI 拆成 User 消息 + `load_skill` 工具卡，各自选中；Tool、Thought、活动组选中与折叠不变。  
姊妹：`2026-09-11-tui-outer-inset-design.md`（左右 inset 列给框用）；`2026-09-11-tui-user-bar-vpad-design.md`（User `›` / `USER_BG` 不因选中挪位）。

## 1. 目标与非目标

### 目标

1. Scrollback 焦点下，↑↓ 按 transcript 顺序走过 **User、Assistant、Tool、Thought**。用户调用的 Skill 是紧随 User 的独立 Tool 卡，各占一个选中位。
2. 选中 User / Assistant 时，在左右 inset 画整段框，包住该条在 viewport 里的每一行。User 的 `›`、`USER_BG`、Assistant 折行都不动。
3. 点击这两类消息会选中，不折叠。
4. `[` / `]` 跳到目标 User 后选中它。
5. Enter / ←→ 对普通 User / Assistant 仍是空操作。复制仍走拖选和 `/copy`。

### 非目标

- System、Worked 仍不可选（与 Grok 一致）。
- 工具 / Thought / 活动组选中仍是标题 `SELECT_BG`，不加框。
- 不做块复制、折叠长 Assistant、全屏查看、vim `j`/`k`。
- 不改 `outer_hpad`，不为选中框加第三列。
- 不改 wrap、`paint_user_line` 前缀、clipboard、活动组、README、`/help`、footer。
- 不画上下的 `─`（Grok 的 `SelectionBox` 也只画角和竖边）。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 可选集合 | 全部 User + Assistant + 已有 Tool/Thought | 对齐截图里的 message；Grok 的 System / Worked 也跳过 |
| 框的位置 | 终端第 0 列和第 `width-1` 列，不进 `content_cols` | 宽屏已有左右各 2 列 inset；选中不把 `›` 右推 |
| 框的范围 | 该条在 viewport 里的每一行 | 长 Assistant 必须整段能看见框；Grok 框的是整块 entry |
| 角 | 正文上一屏幕行 `┌┐`、下一屏幕行 `└┘`（Grok `SelectionBox`） | 角标不能画在正文行，否则和 `›` / USER_BG 错位 |
| 闭合 | 左右都画；不画 `─` | 用户确认两边都画；Grok 也不画横边 |
| 滚出 | 被裁那一侧不画角，竖边仍用 `│` | `┆` 在终端里看起来像一列点，用户当成坏线 |
| 颜色 | `theme::FRAME`（`#343048`），不加粗 | Grok Oscura `selection_border`。比 `DIM` `#6A6A6A` 淡，不跟 `›` 和正文抢 |
| 工具选中 | 保持标题 `SELECT_BG` | 本次只补 message |
| skill User | User 框只包 `›` 命令行；Skill 卡按 Tool 选中（`SELECT_BG`，无 message box） | 对齐 Grok：query 和 Skill 是两条 |
| 跳回合 | `[`/`]` 按 **scroll 偏移** 找下一条 User，滚完后写 `selection`；`follow == false` 时再 `reveal`。不调用完整 `select_target` | `select_target` 总会 `leave_follow`，会把最后一条 User 的 `return_to_bottom` 撤掉 |
| 复制 / 折叠 | 不做 | 用户只要能选中；字母键仍回输入框 |

## 3. 选中模型

`scrollback.interactive_targets` 与 `line_hit.interactive` 从

```text
Thought | Tool
```

扩成

```text
User | Assistant | Thought | Tool
```

活动组逻辑不动（User / Assistant 从不进组）。空 Assistant 也占一个选中位，和空 User 一样。

测试 helper `TranscriptModel::interactive_ids()` 用同一过滤。不要为了保住旧测试把 User 再剔掉。

Tab 进 scrollback 仍选 viewport 里最靠近底部的可交互块。有刚刷出的 Assistant 时落到它，不再总是最后一条工具。viewport 里一个都没有则 `selection = None`。

`Focus::Input` 时不画选中框、也不画工具选中条。`selection` 可以留着；再 Tab 进 scrollback 按「底部最近可交互块」重选，不恢复上一次选中（与今日相同）。

session replace 仍清 selection；条目消失走现有 `resolved_selection`。

## 4. 选中框几何

`outer_hpad` 不变：`width >= 40 → 2`，`>= 8 → 1`，否则 `0`。`transcript_area.x` 仍是 `pad`。框叠在已有 inset 和空隙行上，不重排、不改 wrap。

| 终端宽 | pad | 效果 |
| --- | --- | --- |
| ≥ 40 | 2 | 第 0 列左边、第 `width-1` 列右边；与内容之间各留 1 列空 inset。单行 User 看起来是 `│ › …` |
| 8–39 | 1 | 竖边紧贴内容（`│› …` / 右边贴最后一列） |
| < 8 | 0 | 不画框，选中状态仍在 |

字符（Grok `border_chars`，无 `─`）：

| 位置 | 整段可见 | 该侧内容滚出 viewport |
| --- | --- | --- |
| 左右竖边 | `│` | 仍是 `│`（不画 `┆`） |
| 顶 | 正文上一行画 `┌┐`（与 Grok 一样，可以落在 header / vpad 的左右 gutter） | 不画 `┌┐` |
| 底 | 正文下一行画 `└┘`（可以落在 cue / 输入框的左右 gutter） | 不画 `└┘` |

画在 transcript `Paragraph` **之后**，写 `buffer[(x, y)]`，`fg = theme::FRAME`（`#343048`），`modifier` 空（不加粗、不用 `Modifier::DIM`）。`y` 用**本帧** `screen.transcript.y + row`（`self.transcript_area` 在 `draw` 返回后才写回，不能用来算本帧坐标）。`x` 为 `0` 和 `self.width - 1`。

**哪些行算「这条消息」：** viewport 里 `line_hit.target == selection` 的每一行。User 的 `›` 正文、Assistant 的 markdown / 空行进框。Skill 卡是独立 Tool，不进 User 框。空隙行 `line_hit` 为 `None`，画角用，不画 `│`；点击这些角行仍选中该 User / Assistant。

**角：**

- 对齐 Grok `SelectionBox`：正文行只画 `│`，`┌┐` 在第一条可见正文的上一屏幕行，`└┘` 在最后一条可见正文的下一屏幕行。
- header 和 transcript 之间空 1 行（Grok `status_gap`），只要 header 在且 transcript 还剩超过 1 行。上角画在这行 gutter，**不**把分支 / cwd 框进去。矮屏同样留空，避免 `┌` 落在顶栏。
- `x` 仍是 `0` 和 `width-1`（outer inset）。输入框正文从 `pad` 开始，下角落在左右 gutter，不覆盖 `╭`。
- 第一条可见正文的屏幕 `y == 0` 时没地方画上角（与 Grok `y_top > 0` 相同），正文仍是 `│`。
- 下一行超出 buffer 则 `buf.area().contains` 丢掉下角。
- 不要把 `┌`/`└` 画在正文行上：角标只占半格，会和 `›` / USER_BG 错位。

**裁切：**

- 顶被裁：viewport 第 0 行属于该条，且 `offset > 0` 时上一行 scroll 行仍属于该条。此时不画 `┌┐`，第一条可见行左右用 `│`。
- 底被裁：viewport 最后一行属于该条，且下一条 scroll 行仍属于该条。此时不画 `└┘`，最后一条可见行左右用 `│`。
- 同一行既是顶又是底被裁（只露出一行）：左右都是 `│`。

该条完全在屏外或 `pad == 0` 则不写。inset 底仍是 `Color::Reset`，框不铺 `USER_BG`。

不改 `render.rs` wrap，不往 User/Assistant 行里插前缀 span。角可以画到 transcript 上一行 / 下一行的 gutter（Grok 同样把角画出 inner_area）。

示意（pad=2，整条可见）：

```text
┌                                ┐   ← 该条上方空隙行（第 0 列 / 最后一列）
│ › hello                        │   ← 该条每一行
│ wrapped                        │
└                                ┘   ← 该条下方空隙行
```

首行滚出、后半截还在：看不见 `┌┐`，可见正文左右都是 `│`。

### 与其它选中 chrome

| 选中 | 框 | `SELECT_BG` |
| --- | --- | --- |
| 普通 User / Assistant | 该条可见的每一行 + 两侧空隙上的角 | 无（正文没有 `interactive_header`） |
| 带 skill 的 User | 整条 entry（标题+正文）+ 角 | skill 标题行（现有 header 条件） |
| Tool / Thought / 活动组 | 无 | 标题行（不变） |

## 5. 键盘与鼠标

**↑↓**：`move_selection`，序列 = 上一节 interactive 列表，到头 clamp，不循环。

**Enter / ← / →**

| 选中 | 行为 |
| --- | --- |
| Tool / Thought / 活动组 | 不变 |
| 普通 User / Assistant | 空操作（`toggle_collapsed` 已忽略它们） |
| 带 skill 的 User | 仍折叠/展开 skill 体 |

字母键仍跳回输入框。不增加 `y` 复制。

**`[` / `]`**：仍按 `user_line_starts` 相对 **当前 `scroll` 偏移** 跳回合，不按当前 `selection`。follow 在底部时 `[` 可能落到「`start < scroll` 的最后一条 User」，也就是自己——这是现有跳转语义，本次不改。滚完后 `selection = Member(id)`；若当时 `follow == false` 再 `reveal`。**不要**调用完整 `select_target`（它总是 `leave_follow_for_selection`，会把最后一条 User 的 `return_to_bottom` 撤掉）。空列表空操作。只在 scrollback 焦点下有效。

PageUp / PageDown / Home / End 仍只滚 viewport，不改 selection。

**鼠标**：User / Assistant 行没有 tool header，进入 `body_hits`。单击：焦点到 scrollback 并选中，不折叠，并停止 follow。带 skill 的标题行仍走 `header_hits`，和 Tool / Thought / 活动组一样：未选中时单击只选中；按下时已经是 scrollback 选中项，松开才切换折叠。输入焦点下不画选中，这时单击只选中。命中矩形含左右 outer inset（第 0 列和第 `width-1` 列），点框线与点正文一样选中。点输入框、cue、overlay 不变。空隙行仍无 `line_hit`，点角所在的空隙不选中。

## 6. 模块

| 文件 | 改什么 |
| --- | --- |
| `crates/nanobuild/src/tui/scrollback.rs` | `interactive_targets` / `line_hit.interactive`（已落地） |
| `crates/nanobuild/src/tui/transcript.rs` | `interactive_ids()` 同一过滤（已落地） |
| `crates/nanobuild/src/tui/app.rs` | 用整框替换单行 `[`；`jump_user` 写 `selection`，`follow == false` 时 `reveal`（跳转已落地） |

hits 随 `interactive == true` 自动进 `body_hits`，不必新 hit 类型。Enter / ←→ 对普通 message 已是空操作。

## 7. 测试

先红后绿。选中模型（membership / ↑↓ / Tab / Enter / 点击）已有测试，chrome 测试从「第 0 列一个 `[`」改成整框。

- 一条 User + 一条 Assistant + 一条 Tool + System + Worked：先断言 `entries()` 里有 System 和 Worked，再断言 `interactive_targets` 只有前三个、顺序与 transcript 一致。（已有）
- 80×24、scrollback 选中第一条 User：正文行左右 `'│'`，`(2, user_y) == '›'`；上一行（header/vpad gutter）`'┌'` `'┐'`；下一行 `'└'` `'┘'`。`USER_BG` 从内容区起，框格子不是 `USER_BG`。
- 选中 Assistant（前面有 User，因此有上方空隙）：正文左右 `'│'`，该行没有 `SELECT_BG`；上一行空隙 `(0, y-1) == '┌'` 且 `(width-1, y-1) == '┐'`；若下方空隙仍在 viewport，则 `'└'` `'┘'`。
- 输入焦点：即使 `selection` 还在，第 0 列和最后一列仍是空格。现有 `wide_layout_leaves_gutter_and_rounded_input` 在默认 Input 焦点下继续成立。
- 20 列：正文第 0 列 `'│'`、第 19 列 `'│'`；上一行 `'┌'` `'┐'`；`›` 在第 1 列（pad=1）。
- 宽 7、高 24：transcript 仍有行；不画 `'│'` / `'┌'` / `'┆'`。
- 两行 User：两行正文左右都是 `'│'`，上一行 `'┌'` `'┐'`。
- 长 User 首行滚出、后半截仍在：第一条可见正文左右是 `'│'`，没有 `'┌'`，也没有 `'┆'`。Tab 进 scrollback 会 `reveal` 把首行拉回，必须再按 End 才能测到裁切。
- 最后一条 User 的最后一行贴着 transcript 底：正文左右 `'│'`，下一屏幕行（可在输入框 gutter）`'└'` `'┘'`。
- 选中 Tool：工具行第 0 列和最后一列不是框字符，标题仍有 `SELECT_BG`。
- 带 skill 的 User：prompt 在标题前面，prompt 与标题行左右都是 `'│'`，prompt 上一行 `'┌'` `'┐'`；标题仍有 `SELECT_BG`。
- 视口顶部就是第一条 User：正文 `'│'`，header/vpad 行的左右 gutter `'┌'` `'┐'`（Grok `y_top - 1`）。
- Tab 进 scrollback：viewport 底部是 Assistant 时选中它。（已有）
- 点击 User 正文：焦点 scrollback 且选中该条。Enter 对普通 User 保持 `skill: None`；对带 skill 的 User 仍折叠。（已有）
- `[` / `]`：按 scroll 偏移跳到目标 User **并且** `selection` 是它；落地后正文左右是 `'│'`，不是 `'['`。

现有把 `interactive_ids()[0]` 当成「第一条工具」的测试，若 fixture 先 `echo_user`，下标会变成 User。按类型找，或先选中工具。

## 8. README

不改。footer 已是 `↑/↓ select · ←/→ fold · Tab/Esc input`。
