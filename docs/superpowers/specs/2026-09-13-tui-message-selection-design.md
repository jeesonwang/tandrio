# TUI User / Assistant 选中

日期：2026-09-13  
状态：已确认，待实施  
范围：scrollback 焦点下可选中普通 User、Assistant；选中时在左 inset 画 `[`。  
参考：Grok Build 选中 User 左边 `[`；`SystemMessageBlock::is_selectable == false`；`SessionEvent::TurnCompleted`（`Worked for …`）非 recap 不可导航。  
修订：`2026-08-26-tui-interaction-and-rendering-design.md` §5.1「Tool/Thought 以外的条目本次不可选择」；§5.2 `[`/`]` 只滚到 User 首行、不选中。带 skill 的 User、Tool、Thought、活动组选中与折叠不变。  
姊妹：`2026-09-11-tui-outer-inset-design.md`（左 inset 列给 `[` 用）；`2026-09-11-tui-user-bar-vpad-design.md`（User `›` / `USER_BG` 不因选中挪位）。

## 1. 目标与非目标

### 目标

1. Scrollback 焦点下，↑↓ 按 transcript 顺序走过 **User、Assistant、Tool、Thought**（带 skill 的 User 本来就可选，并进同一条序列，不拆两条）。
2. 选中 User / Assistant 时，终端第 0 列画 `[`。User 的 `›`、`USER_BG`、Assistant 折行都不动。
3. 点击这两类消息会选中，不折叠。
4. `[` / `]` 跳到目标 User 后选中它。
5. Enter / ←→ 对普通 User / Assistant 仍是空操作。复制仍走拖选和 `/copy`。

### 非目标

- System、Worked 仍不可选（与 Grok 一致）。
- 工具 / Thought / 活动组选中仍是标题 `SELECT_BG`，不加 `[`。
- 不做块复制、折叠长 Assistant、全屏查看、vim `j`/`k`。
- 不改 `outer_hpad`，不为括号加第三列。
- 不改 wrap、`paint_user_line` 前缀、clipboard、活动组、README、`/help`、footer。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 可选集合 | 全部 User + Assistant + 已有 Tool/Thought | 对齐截图里的 message；Grok 的 System / Worked 也跳过 |
| 括号位置 | 终端第 0 列，不进 `content_cols` | 宽屏已有 2 列 inset；选中不把 `›` 右推 |
| 括号行 | 该条消息正文在 viewport 里的第一行 | 首行滚出后仍能看见选中；skill 标题不算正文 |
| 闭合 | 不画 `]` | 用户选定的 mockup 只有 `[` |
| 颜色 | `theme::DIM`（`#6A6A6A`），不加粗 | 截图是中性灰，不跟 `›`（DIM+BOLD）和正文抢 |
| 工具选中 | 保持标题 `SELECT_BG` | 本次只补 message |
| skill User | `[` 在用户正文；skill 标题仍 `SELECT_BG` | 正文是 message，标题是可折叠头 |
| 跳回合 | `[`/`]` 按 **scroll 偏移** 找下一条 User，滚完后写 `selection`；`follow == false` 时再 `reveal`。不调用完整 `select_target` | `select_target` 总会 `leave_follow`，会把最后一条 User 的 `return_to_bottom` 撤掉 |
| 复制 / 折叠 | 不做 | 用户只要能选中；字母键仍回输入框 |

## 3. 选中模型

`scrollback.interactive_targets` 与 `line_hit.interactive` 从

```text
Thought | Tool | User { skill: Some(_) }
```

扩成

```text
User | Assistant | Thought | Tool
```

活动组逻辑不动（User / Assistant 从不进组）。空 Assistant 也占一个选中位，和空 User 一样。

测试 helper `TranscriptModel::interactive_ids()` 用同一过滤。不要为了保住旧测试把 User 再剔掉。

Tab 进 scrollback 仍选 viewport 里最靠近底部的可交互块。有刚刷出的 Assistant 时落到它，不再总是最后一条工具。viewport 里一个都没有则 `selection = None`。

`Focus::Input` 时不画 `[`、也不画工具选中条。`selection` 可以留着；再 Tab 进 scrollback 按「底部最近可交互块」重选，不恢复上一次选中（与今日相同）。

session replace 仍清 selection；条目消失走现有 `resolved_selection`。

## 4. 括号几何

`outer_hpad` 不变：`width >= 40 → 2`，`>= 8 → 1`，否则 `0`。`transcript_area.x` 仍是 `pad`。

| 终端宽 | pad | 效果 |
| --- | --- | --- |
| ≥ 40 | 2 | `[` + 一列空格 + 内容，看起来是 `[ › …` |
| 8–39 | 1 | `[` 紧贴内容（`[› …`） |
| < 8 | 0 | 不画括号，选中状态仍在 |

画在 transcript `Paragraph` **之后**，写 `buffer[(0, y)]`，`fg = theme::DIM`。`y` 用**本帧** `screen.transcript.y + row`（`self.transcript_area` 在 `draw` 返回后才写回，不能用来算本帧坐标）。`row` 是该条 **消息正文** 在当前 viewport 里的第一行（User 的 `›` 正文、Assistant 的 markdown 行）。skill 标题不算正文：正文滚出后只留 skill 的 `SELECT_BG`，不在 skill 行画 `[`。首行滚出、后半截还在时，`[` 画在仍可见的那一行正文上。该条正文完全在屏外或 `pad == 0` 则不写。续行第 0 列保持 inset 空格。inset 底仍是 `Color::Reset`，`[` 不铺 `USER_BG`。

不改 `render.rs` wrap，不往 User/Assistant 行里插前缀 span。

### 与其它选中 chrome

| 选中 | `[` | `SELECT_BG` |
| --- | --- | --- |
| 普通 User / Assistant | 该条可见首行 | 无（正文没有 `interactive_header`） |
| 带 skill 的 User | 用户正文可见首行 | skill 标题行（现有 header 条件） |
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

**鼠标**：User / Assistant 行没有 tool header，进入 `body_hits`。单击：焦点到 scrollback 并选中，不折叠。带 skill 的标题行仍走 `header_hits`：按下选中，松开切换折叠。点输入框、cue、overlay 不变。

## 6. 模块

| 文件 | 改什么 |
| --- | --- |
| `crates/nanobuild/src/tui/scrollback.rs` | `interactive_targets` / `line_hit.interactive` |
| `crates/nanobuild/src/tui/transcript.rs` | `interactive_ids()` 同一过滤 |
| `crates/nanobuild/src/tui/app.rs` | 画 `[`；`jump_user` 写 `selection`，`follow == false` 时 `reveal` |

hits 随 `interactive == true` 自动进 `body_hits`，不必新 hit 类型。Enter / ←→ 对普通 message 已是空操作。

## 7. 测试

先红后绿。

- 一条 User + 一条 Assistant + 一条 Tool + System + Worked：先断言 `entries()` 里有 System 和 Worked，再断言 `interactive_targets` 只有前三个、顺序与 transcript 一致。
- 80×24、scrollback 选中 User：`(0, user_y) == '['`，`(1, user_y) == ' '`，`(2, user_y) == '›'`，正文 `h` 仍在第 4 列；`USER_BG` 从内容区起。
- 选中 Assistant：第 0 列 `'['`，该行没有 `SELECT_BG`。
- 输入焦点：即使 `selection` 还在，第 0 列仍是空格。现有 `wide_layout_leaves_gutter_and_rounded_input` 在默认 Input 焦点下继续成立。
- 20 列：`'['` 在第 0 列；User 的 `›` 在第 1 列（pad=1，内容区从第 1 列起）。
- 宽 7、高 24：transcript 仍有行；不画 `'['`。
- 两行 User：括号只在该条可见的最上一行；续行第 0 列空格。
- 长 User 首行滚出、后半截仍在：`'['` 画在仍可见的那一行正文上，不是消失。
- 选中 Tool：工具行第 0 列空格，标题仍有 `SELECT_BG`。
- Tab 进 scrollback：viewport 底部是 Assistant 时选中它。
- 点击 User 正文：焦点 scrollback 且选中该条。Enter 对普通 User 保持 `skill: None`；对带 skill 的 User 仍折叠。
- `[` / `]`：按 scroll 偏移跳到目标 User **并且** `selection` 是它。

现有把 `interactive_ids()[0]` 当成「第一条工具」的测试，若 fixture 先 `echo_user`，下标会变成 User。按类型找，或先选中工具。

## 8. README

不改。footer 已是 `↑/↓ select · ←/→ fold · Tab/Esc input`。
