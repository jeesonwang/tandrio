# TUI User / Assistant 选中 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Scrollback 焦点下可选中 User 和 Assistant；选中时在左右 inset 画 Grok 式整段框（`┌┐│└┘`，滚出 `┆`），不挪 User 的 `›` / 底色。

**Architecture:** 把 `TranscriptEntry::is_interactive()` 扩成 User + Assistant + Thought + Tool。导航 / 点击走现有 `interactive_targets` 和 `body_hits`。选中框不进 wrap：transcript `Paragraph` 画完后往第 0 列和第 `width-1` 列写框字符；角画在相邻空隙行。`[`/`]` 跳回合后写入 `selection`，但不走完整 `select_target`（避免把最后一条 User 的 `return_to_bottom` 撤掉）。

**Tech Stack:** 现有 ratatui TUI、`ScrollbackCache`、`InteractionTarget`、`outer_hpad`。

**Status:** Task 1 和 Task 3 已落地（`a268ed3`、`b48ef67`）。Task 2 曾画单行 `[`（`54de5a7`）；按修订后的 spec §4 整框重做 Task 2，并把 `jump_user_selects_the_landed_user` 里对 `'['` 的断言改成 `'│'`。不要重做 Task 1 / 3 的选中逻辑。

## Global Constraints

- Spec: `docs/superpowers/specs/2026-09-13-tui-message-selection-design.md`
- System、Worked 不可选。工具 / Thought / 活动组不加框，标题仍用 `SELECT_BG`。
- 不改 wrap、`paint_user_line`、`outer_hpad`、clipboard、活动组、README、`/help`、footer。
- 不做块复制、折叠长 Assistant、全屏查看、vim `j`/`k`。
- 不画上下的 `─`。框用 `theme::DIM`（`#6A6A6A`），不加粗、不用 `Modifier::DIM`。
- 角只写在 `screen.transcript` 的 y 范围内；不写到 header / cue / 输入框。
- 测试先红后绿。`interactive_ids()` 必须与导航同一过滤，不要为了保绿把 User 剔掉。

## File map

| 文件 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/transcript.rs` | `TranscriptEntry::is_interactive()`；`interactive_ids()` 用它 |
| `crates/nanobuild/src/tui/scrollback.rs` | `line_hit.interactive`、`interactive_targets` 用 `is_interactive()` |
| `crates/nanobuild/src/tui/app.rs` | 画整段选中框；`jump_user` 写入 selection；改被序列变化打到的测试 |

不新增文件。`render.rs` 不改。

---

### Task 1: User / Assistant 进入选中序列

**Files:**
- Modify: `crates/nanobuild/src/tui/transcript.rs` (`TranscriptEntry::id` 旁、`interactive_ids`)
- Modify: `crates/nanobuild/src/tui/scrollback.rs` (`line_hit`、`interactive_targets`、`sample_model`)
- Modify: `crates/nanobuild/src/tui/app.rs` (`scrollback_keys_navigate_fold_and_users` 以及所有被 `interactive_ids` 下标打到的测试)
- Test: 同上三个文件的 `#[cfg(test)]`

**Interfaces:**
- Consumes: `TranscriptEntry`、`InteractionTarget::Member`、现有 `move_selection` / `enter_scrollback` / `body_hits`
- Produces:

```rust
impl TranscriptEntry {
    pub(crate) fn is_interactive(&self) -> bool {
        matches!(
            self,
            Self::User { .. }
                | Self::Assistant { .. }
                | Self::Thought { .. }
                | Self::Tool { .. }
        )
    }
}
```

`interactive_ids()`、`line_hit.interactive`、`interactive_targets` 的 `None` 分支都改成 `entry.is_interactive()`（组头分支不动：组 snapshot 仍是 Tool）。

- [ ] **Step 1: Write the failing tests**

在 `scrollback.rs` 测试模块把 `use crate::tui::TranscriptModel` 改成 `use crate::tui::{SystemKind, TranscriptModel}`，在 `sample_model` 附近加：

```rust
#[test]
fn user_and_assistant_are_interactive_system_and_worked_are_not() {
    let mut model = TranscriptModel::default();
    model.echo_user("hello-user", now());
    model.apply_event(
        &SessionEvent::TextDelta {
            text: "hello-asst".into(),
        },
        now(),
        tick(),
    );
    finish_tool(&mut model, "c1", "bash", "ls");
    model.system("sys-note", SystemKind::Info);
    model.begin_turn(tick());
    model.apply_event(
        &SessionEvent::TurnEnded {
            prompt_id: "p1".into(),
            outcome: TurnOutcome::Completed {
                final_text: String::new(),
            },
        },
        now(),
        tick(),
    );

    assert!(
        model
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::System { text, .. } if text == "sys-note")),
        "fixture must actually contain System"
    );
    assert!(
        model
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Worked { .. })),
        "fixture must actually contain Worked"
    );

    let mut cache = ScrollbackCache::new();
    cache.sync(&model, 80);
    let kinds: Vec<&str> = cache
        .interactive_targets()
        .into_iter()
        .map(|target| match model.entry(target.entry_id()) {
            Some(TranscriptEntry::User { .. }) => "user",
            Some(TranscriptEntry::Assistant { .. }) => "assistant",
            Some(TranscriptEntry::Tool { .. }) => "tool",
            Some(TranscriptEntry::Thought { .. }) => "thought",
            Some(TranscriptEntry::System { .. }) => "system",
            Some(TranscriptEntry::Worked { .. }) => "worked",
            None => "missing",
        })
        .collect();
    assert_eq!(kinds, ["user", "assistant", "tool"]);
    assert_eq!(model.interactive_ids().len(), 3);
}
```

`SystemKind` 从 `crate::tui::SystemKind` 引入（scrollback 测试模块现有 `use super::*` 拿不到它）。`Worked` 必须真的进 `entries()`（`begin_turn` + `TurnEnded::Completed`）。

把 `app.rs` 里的 `scrollback_keys_navigate_fold_and_users` 改成按类型取 id，并断言 ↑↓ 顺序是 User → Assistant → Thought → Tool → User：

```rust
fn entry_id_of<F>(v: &TuiView, pred: F) -> EntryId
where
    F: Fn(&TranscriptEntry) -> bool,
{
    v.transcript
        .entries()
        .iter()
        .find(|e| pred(e))
        .map(TranscriptEntry::id)
        .expect("entry")
}

#[test]
fn scrollback_keys_navigate_fold_and_users() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("user-one");
    v.apply_event(&SessionEvent::TextDelta {
        text: "assistant-one".into(),
    });
    v.apply_event(&SessionEvent::ReasoningDelta {
        text: "thought body".into(),
    });
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "ls".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolOutputDelta {
        call_id: "c1".into(),
        name: "bash".into(),
        text: "tool-body\n".into(),
    });
    v.echo_user("user-two");
    let _ = v.draw();

    let user_one = entry_id_of(&v, |e| {
        matches!(e, TranscriptEntry::User { text, .. } if text == "user-one")
    });
    let assistant = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
    let thought = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Thought { .. }));
    let tool = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Tool { .. }));
    let user_two = entry_id_of(&v, |e| {
        matches!(e, TranscriptEntry::User { text, .. } if text == "user-two")
    });

    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_two)));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(InteractionTarget::Member(tool)));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(InteractionTarget::Member(thought)));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(InteractionTarget::Member(assistant)));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_one)));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(
        v.selection,
        Some(InteractionTarget::Member(user_one)),
        "clamp at first message"
    );

    v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(matches!(
        v.transcript.entry(user_one),
        Some(TranscriptEntry::User { skill: None, .. })
    ));

    v.handle_crossterm(key_code(KeyCode::Down));
    v.handle_crossterm(key_code(KeyCode::Down));
    assert_eq!(v.selection, Some(InteractionTarget::Member(thought)));
    v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Thought {
            collapsed: false,
            ..
        }
    )));
    v.handle_crossterm(key_code(KeyCode::Enter));
    v.handle_crossterm(key_code(KeyCode::Right));
    v.handle_crossterm(key_code(KeyCode::Left));
    assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
        e,
        TranscriptEntry::Thought {
            collapsed: true,
            ..
        }
    )));

    let user_y = find_row(&v, "user-one").expect("user row");
    v.handle_crossterm(mouse_down(content_x(&v).saturating_add(2), user_y));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_one)));

    fill_users(&mut v, 30);
    let _ = v.draw();
    if v.focus == Focus::Scrollback {
        v.handle_crossterm(key_code(KeyCode::Tab));
    }
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.handle_crossterm(key_code(KeyCode::Home));
    assert!(!v.follow);
    assert_eq!(v.scroll, 0);
    v.handle_crossterm(key(']'));
    let after_first = v.scroll;
    assert!(after_first > 0);
    v.handle_crossterm(key(']'));
    assert!(v.scroll >= after_first);
    v.handle_crossterm(key('['));
    v.handle_crossterm(key_code(KeyCode::End));
    assert!(v.follow);
}
```

在 `enter_scrollback_after_echo_user_uses_follow_viewport` 里删掉 `assert_eq!(ids.len(), 2)`，改成 `tool_id(&v, "top")` 和 `thought_id(&v)`。

再加一条 Tab 选中底部 Assistant 的测试（可放在 `scrollback_keys_navigate_fold_and_users` 旁）：

```rust
#[test]
fn tab_into_scrollback_selects_bottom_assistant() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("prompt-one");
    finish_view_tool(&mut v, "c1", "bash", "mid-cmd");
    v.apply_event(&SessionEvent::TextDelta {
        text: "unique-assistant-reply".into(),
    });
    let _ = v.draw();
    let asst = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Scrollback);
    assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));
}

#[test]
fn enter_toggles_skill_user_not_plain_user() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("plain-user");
    v.echo_skill_user("p1", "demo-skill", "unique-skill-prompt");
    let _ = v.draw();
    let plain = entry_id_of(&v, |e| {
        matches!(e, TranscriptEntry::User { text, skill: None, .. } if text == "plain-user")
    });
    let skill = entry_id_of(&v, |e| {
        matches!(e, TranscriptEntry::User { skill: Some(_), .. })
    });
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.selection, Some(InteractionTarget::Member(skill)));
    assert!(matches!(
        v.transcript.entry(skill),
        Some(TranscriptEntry::User {
            skill: Some(s),
            ..
        }) if s.collapsed
    ));
    v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(matches!(
        v.transcript.entry(skill),
        Some(TranscriptEntry::User {
            skill: Some(s),
            ..
        }) if !s.collapsed
    ));
    v.handle_crossterm(key_code(KeyCode::Up));
    assert_eq!(v.selection, Some(InteractionTarget::Member(plain)));
    v.handle_crossterm(key_code(KeyCode::Enter));
    assert!(matches!(
        v.transcript.entry(plain),
        Some(TranscriptEntry::User { skill: None, .. })
    ));
}
```

- [ ] **Step 2: Run tests to verify they fail**

```bash
cargo test -p nanobuild --lib -- user_and_assistant_are_interactive_system_and_worked_are_not scrollback_keys_navigate_fold_and_users tab_into_scrollback_selects_bottom_assistant enter_toggles_skill_user_not_plain_user --nocapture
```

Expected: FAIL。membership 测试拿不到 user/assistant；导航测试 Tab 仍落在 tool 而不是 `user-two`。

- [ ] **Step 3: Implement membership**

`transcript.rs`：

```rust
impl TranscriptEntry {
    pub fn id(&self) -> EntryId { /* unchanged */ }

    pub(crate) fn is_interactive(&self) -> bool {
        matches!(
            self,
            Self::User { .. }
                | Self::Assistant { .. }
                | Self::Thought { .. }
                | Self::Tool { .. }
        )
    }
}
```

```rust
pub fn interactive_ids(&self) -> Vec<EntryId> {
    self.entries
        .iter()
        .filter(|entry| entry.is_interactive())
        .map(TranscriptEntry::id)
        .collect()
}
```

`scrollback.rs` `line_hit`：

```rust
interactive: entry.snapshot.is_interactive(),
```

`interactive_targets` 的 `None` 分支：

```rust
None => {
    if entry.snapshot.is_interactive() {
        out.push(InteractionTarget::Member(entry.id));
    }
}
```

- [ ] **Step 4: Fix existing tests, then PASS**

`is_interactive` 会让一批旧测试把 `interactive_ids()[0]` 当成工具/Thought，实际拿到 User 或空 Assistant。按类型找，不要改 helper 过滤。

必改：

- `scrollback.rs` `sample_model`：`interactive_ids()[0]` 在 echo_user + TextDelta + Thought 之后，改成按 `TranscriptEntry::Thought` 找。
- `transcript.rs` `replayed_legacy_read_keeps_its_result_body`：空 Assistant 在工具前面，改成找 `Tool`。
- `app.rs` `enter_scrollback_after_echo_user_uses_follow_viewport`：`ids.len() == 2` 会变成 42。
- `app.rs` `scrollback_keys_navigate_fold_and_users`：见 Step 1。

然后：

```bash
cargo test -p nanobuild --lib -- tui::
```

Expected: PASS。失败的 `interactive_ids()[0]` 一律改成 `tool_id` / `thought_id` / `entry_id_of`。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/scrollback.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): select user and assistant messages in scrollback"
```

---

### Task 2: 左右 inset 画整段选中框

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（替换 `message_selection_bracket_row` 和 `draw_at` 里画 `'['` 的那段；改现有 `'['` 测试）
- Test: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Consumes: Task 1 的 `is_interactive`、`Focus::Scrollback`、`InteractionTarget`、`outer_hpad`、`line_hit`（空隙行 `line_hit` 为 `None`）
- Produces:

```rust
fn message_selection_box_cells(
    &self,
    offset: usize,
    height: usize,
    transcript: Rect,
) -> Vec<(u16, u16, &'static str)>
```

规则（与 spec §4 逐字对齐）：

- `focus != Scrollback` → 空
- `outer_hpad(self.width) == 0` → 空
- `selection` 不是 `Member` 指向的 User / Assistant → 空
- 收集 viewport 里 `line_hit(offset+row).target == selection` 的每一行，**包括** `interactive_header`
- 左 `x = 0`，右 `x = self.width - 1`
- 顶被裁：`first == 0 && offset > 0` 且上一行 scroll 仍属于该条 → 第一条可见行用 `┆`，不画 `┌┐`
- 底被裁：`last + 1 == height` 且下一行 scroll 仍属于该条 → 最后一条可见行用 `┆`，不画 `└┘`
- 其余可见行左右 `│`
- `!top_clipped && first > 0` 且上一行 `line_hit` 为 `None` → 该行画 `┌┐`
- `!bottom_clipped && last + 1 < height` 且下一行 `line_hit` 为 `None` → 该行画 `└┘`
- 角和竖边的 y 必须落在 `transcript` 的 y 范围内，不要写到 header / 输入框

在 `draw_at` 里，`offset` / `page` / `screen.transcript` 已算完之后、`terminal.draw` 之前：

```rust
let box_cells = self.message_selection_box_cells(
    offset,
    page as usize,
    screen.transcript,
);
```

闭包里 transcript `Paragraph`（以及 `render_text_selection`）之后，删掉单行 `'['`，改为：

```rust
if !box_cells.is_empty() {
    let buf = f.buffer_mut();
    for (x, y, ch) in &box_cells {
        if buf.area().contains(Position::new(*x, *y)) {
            let cell = &mut buf[(*x, *y)];
            cell.set_symbol(*ch);
            cell.set_fg(rgb(DIM));
            cell.modifier = Modifier::empty();
        }
    }
}
```

`message_selection_box_cells` 实现：

```rust
fn message_selection_box_cells(
    &self,
    offset: usize,
    height: usize,
    transcript: Rect,
) -> Vec<(u16, u16, &'static str)> {
    const V: &str = "│";
    const DASH: &str = "┆";
    const TL: &str = "┌";
    const TR: &str = "┐";
    const BL: &str = "└";
    const BR: &str = "┘";

    if self.focus != Focus::Scrollback {
        return Vec::new();
    }
    if outer_hpad(self.width) == 0 {
        return Vec::new();
    }
    let Some(InteractionTarget::Member(id)) = self.selection else {
        return Vec::new();
    };
    if !matches!(
        self.transcript.entry(id),
        Some(TranscriptEntry::User { .. } | TranscriptEntry::Assistant { .. })
    ) {
        return Vec::new();
    }
    let selection = InteractionTarget::Member(id);
    let rows: Vec<usize> = (0..height)
        .filter(|&row| {
            self.scrollback
                .line_hit(offset.saturating_add(row))
                .is_some_and(|hit| hit.target == selection)
        })
        .collect();
    let Some((first, last)) = rows.first().copied().zip(rows.last().copied()) else {
        return Vec::new();
    };

    let top_clipped = first == 0
        && offset > 0
        && self
            .scrollback
            .line_hit(offset - 1)
            .is_some_and(|hit| hit.target == selection);
    let bottom_clipped = last + 1 == height
        && self
            .scrollback
            .line_hit(offset.saturating_add(height))
            .is_some_and(|hit| hit.target == selection);

    let left_x = 0u16;
    let right_x = self.width.saturating_sub(1);
    let mut cells = Vec::new();
    for row in first..=last {
        let y = transcript.y.saturating_add(row as u16);
        let ch = if (row == first && top_clipped) || (row == last && bottom_clipped) {
            DASH
        } else {
            V
        };
        cells.push((left_x, y, ch));
        cells.push((right_x, y, ch));
    }
    if !top_clipped && first > 0 {
        let above = first - 1;
        if self
            .scrollback
            .line_hit(offset.saturating_add(above))
            .is_none()
        {
            let y = transcript.y.saturating_add(above as u16);
            cells.push((left_x, y, TL));
            cells.push((right_x, y, TR));
        }
    }
    if !bottom_clipped && last + 1 < height {
        let below = last + 1;
        if self
            .scrollback
            .line_hit(offset.saturating_add(below))
            .is_none()
        {
            let y = transcript.y.saturating_add(below as u16);
            cells.push((left_x, y, BL));
            cells.push((right_x, y, BR));
        }
    }
    cells
}
```

删掉 `message_selection_bracket_row`。不要改 `paint_user_line`，不要给 User/Assistant 打 `SELECT_BG`。

- [ ] **Step 1: Write the failing tests**

改现有 `'['` 测试，并补角 / 右边 / 裁切。`entry_id_of` 已是 `app.rs` tests 模块级 helper。在测试模块加：

```rust
fn box_right_x(v: &TuiView) -> u16 {
    v.test_backend().buffer().area().width.saturating_sub(1)
}
```

把 `selected_user_draws_bracket_in_left_inset` 改成：

```rust
#[test]
fn selected_user_draws_box_in_insets() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("hello-gutter");
    v.draw().expect("draw");
    let user_y = find_row(&v, "hello-gutter").expect("user");
    assert_eq!(cell_symbol(&v, 0, user_y), " ");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("selected");
    assert_eq!(v.focus, Focus::Scrollback);
    let user_y = find_row(&v, "hello-gutter").expect("user");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, user_y), "│");
    assert_eq!(cell_symbol(&v, right, user_y), "│");
    assert_eq!(cell_symbol(&v, 1, user_y), " ");
    assert_eq!(cell_symbol(&v, 2, user_y), "›");
    assert_eq!(cell_symbol(&v, 4, user_y), "h");
    let buf = v.test_backend().buffer();
    assert_eq!(buf[(0, user_y)].fg, rgb(DIM));
    assert_eq!(buf[(2, user_y)].bg, rgb(USER_BG));
    assert_ne!(buf[(0, user_y)].bg, rgb(USER_BG));
    assert_ne!(buf[(right, user_y)].bg, rgb(USER_BG));
    if user_y > 0 {
        assert_ne!(
            cell_symbol(&v, 0, user_y - 1),
            "┌",
            "first transcript user has no gap above; do not paint on header\n{}",
            v.test_backend()
        );
    }
}
```

其余测试（替换同名旧测试，或改名后删掉旧的）：

```rust
#[test]
fn input_focus_hides_message_box() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("hello-gutter");
    v.handle_crossterm(key_code(KeyCode::Tab));
    let user = entry_id_of(&v, |e| matches!(e, TranscriptEntry::User { .. }));
    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.focus, Focus::Input);
    assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
    v.draw().expect("input focus");
    let user_y = find_row(&v, "hello-gutter").expect("user");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, user_y), " ");
    assert_eq!(cell_symbol(&v, right, user_y), " ");
    assert_eq!(cell_symbol(&v, 2, user_y), "›");
}

#[test]
fn narrow_selected_user_box_sits_in_one_col_gutter() {
    let mut v = TuiView::headless_for_test(20, 16);
    v.echo_user("hello-gutter");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let user_y = find_row(&v, "hello-gutter").expect("user");
    assert_eq!(cell_symbol(&v, 0, user_y), "│");
    assert_eq!(cell_symbol(&v, 19, user_y), "│");
    assert_eq!(cell_symbol(&v, 1, user_y), "›");
}

#[test]
fn zero_pad_omits_message_box() {
    let mut v = TuiView::headless_for_test(7, 24);
    v.echo_user("hi");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    assert!(
        v.transcript_area.height > 0,
        "7x24 must keep a transcript row\n{}",
        v.test_backend()
    );
    let user_y = find_row(&v, "hi").expect("user");
    let ch = cell_symbol(&v, 0, user_y);
    assert!(
        ch != "│" && ch != "┌" && ch != "┆" && ch != "[",
        "pad=0 must omit the box, got {ch:?}\n{}",
        v.test_backend()
    );
}

#[test]
fn wrapped_user_box_covers_every_visible_body_line() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user(&format!("unique-user-head {}", "word ".repeat(40)));
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let first = find_row(&v, "unique-user-head").expect("first");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, first), "│");
    assert_eq!(cell_symbol(&v, right, first), "│");
    let second = first + 1;
    assert!(
        buffer_row(&v, second).contains("word"),
        "expected wrap\n{}",
        v.test_backend()
    );
    assert_eq!(cell_symbol(&v, 0, second), "│");
    assert_eq!(cell_symbol(&v, right, second), "│");
}

#[test]
fn selected_assistant_draws_box_with_gap_corners() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("prompt-one");
    v.apply_event(&SessionEvent::TextDelta {
        text: "unique-assistant-reply".into(),
    });
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let y = find_row(&v, "unique-assistant-reply").expect("assistant");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, y), "│");
    assert_eq!(cell_symbol(&v, right, y), "│");
    assert_eq!(cell_symbol(&v, 0, y - 1), "┌");
    assert_eq!(cell_symbol(&v, right, y - 1), "┐");
    let below = y + 1;
    if below < v.transcript_area.bottom() {
        assert_eq!(cell_symbol(&v, 0, below), "└");
        assert_eq!(cell_symbol(&v, right, below), "┘");
    }
    let buf = v.test_backend().buffer();
    assert!(
        (0..buf.area().width).all(|x| buf[(x, y)].bg != rgb(SELECT_BG)),
        "assistant must not use SELECT_BG\n{}",
        v.test_backend()
    );
}

#[test]
fn selected_user_box_uses_dashed_when_head_scrolled_off() {
    let mut v = TuiView::headless_for_test(80, 12);
    v.echo_user(&format!("unique-user-head {}", "word ".repeat(200)));
    v.handle_crossterm(key_code(KeyCode::Tab));
    // Tab 的 reveal 会把长 User 的首行拉回视口；再 End 才能测到顶裁切。
    v.handle_crossterm(key_code(KeyCode::End));
    v.draw().expect("draw");
    assert!(
        find_row(&v, "unique-user-head").is_none(),
        "head must be scrolled off under follow\n{}",
        v.test_backend()
    );
    let y = (v.transcript_area.y..v.transcript_area.bottom())
        .find(|&row| buffer_row(&v, row).contains("word"))
        .expect("visible wrap line");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, y), "┆");
    assert_eq!(cell_symbol(&v, right, y), "┆");
    assert_ne!(cell_symbol(&v, 0, y), "┌");
}

#[test]
fn selected_tool_has_no_message_box() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("prompt-one");
    finish_view_tool(&mut v, "c1", "bash", "ls");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let tool_y = find_row(&v, "Run").expect("tool");
    let right = box_right_x(&v);
    assert_eq!(cell_symbol(&v, 0, tool_y), " ");
    assert_ne!(cell_symbol(&v, 0, tool_y), "│");
    assert_ne!(cell_symbol(&v, right, tool_y), "│");
    let buf = v.test_backend().buffer();
    assert!(
        (0..buf.area().width).any(|x| buf[(x, tool_y)].bg == rgb(SELECT_BG)),
        "tool header keeps SELECT_BG\n{}",
        v.test_backend()
    );
}

#[test]
fn skill_user_box_covers_header_and_prompt() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_skill_user("p1", "demo-skill", "unique-skill-prompt");
    v.handle_crossterm(key_code(KeyCode::Tab));
    v.draw().expect("draw");
    let body_y = find_row(&v, "unique-skill-prompt").expect("prompt");
    let header_y = find_row(&v, "demo-skill").expect("skill header");
    let right = box_right_x(&v);
    assert_ne!(header_y, body_y);
    assert_eq!(cell_symbol(&v, 0, body_y), "│");
    assert_eq!(cell_symbol(&v, 0, header_y), "│");
    assert_eq!(cell_symbol(&v, right, body_y), "│");
    assert_eq!(cell_symbol(&v, right, header_y), "│");
    let buf = v.test_backend().buffer();
    assert!(
        (0..buf.area().width).any(|x| buf[(x, header_y)].bg == rgb(SELECT_BG)),
        "skill header keeps SELECT_BG\n{}",
        v.test_backend()
    );
}
```

把 `jump_user_selects_the_landed_user` 末尾的 `assert_eq!(cell_symbol(&v, 0, y), "[");` 改成：

```rust
assert_eq!(cell_symbol(&v, 0, y), "│");
assert_eq!(cell_symbol(&v, box_right_x(&v), y), "│");
```

删掉旧名测试（`selected_user_draws_bracket_in_left_inset` 等），避免两套断言并存。

- [ ] **Step 2: Run tests to verify they fail**

```bash
cargo test -p nanobuild --lib -- selected_user_draws_box_in_insets input_focus_hides_message_box narrow_selected_user_box_sits_in_one_col_gutter zero_pad_omits_message_box wrapped_user_box_covers_every_visible_body_line selected_assistant_draws_box_with_gap_corners selected_user_box_uses_dashed_when_head_scrolled_off selected_tool_has_no_message_box skill_user_box_covers_header_and_prompt jump_user_selects_the_landed_user --nocapture
```

Expected: FAIL（现有实现仍在第 0 列画 `'['`，没有右边、没有角、折行续行空白）。

- [ ] **Step 3: Implement the box paint**

按上面接口替换 `message_selection_bracket_row`。用 `screen.transcript` 的 y，不要用 `self.transcript_area.y`。

- [ ] **Step 4: Run tests to verify they pass**

```bash
cargo test -p nanobuild --lib -- selected_user_draws_box_in_insets input_focus_hides_message_box narrow_selected_user_box_sits_in_one_col_gutter zero_pad_omits_message_box wrapped_user_box_covers_every_visible_body_line selected_assistant_draws_box_with_gap_corners selected_user_box_uses_dashed_when_head_scrolled_off selected_tool_has_no_message_box skill_user_box_covers_header_and_prompt jump_user_selects_the_landed_user wide_layout_leaves_gutter_and_rounded_input tui::
```

Expected: PASS。默认 Input 焦点的 gutter 测试仍要求第 0 列空格。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): draw grok-style selection box around messages"
```

---

### Task 3: `[` / `]` 跳回合后选中该 User

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs` (`jump_user`)
- Test: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Consumes: `user_line_starts() -> Vec<(EntryId, usize)>`、现有 `leave_bottom_at` / `return_to_bottom` / `reveal`
- Produces: `jump_user` 在滚完之后设置 `selection = Some(InteractionTarget::Member(id))`。若当时 `follow == false`，再 `reveal`。**不要**调用完整 `select_target`：它总是 `leave_follow_for_selection`，会把「最后一条 User 触发的 `return_to_bottom`」撤掉。

```rust
fn jump_user(&mut self, dir: i32) {
    self.sync_scrollback();
    let users = self.scrollback.user_line_starts();
    if users.is_empty() {
        return;
    }
    let current = self.scroll;
    let target = if dir < 0 {
        users
            .iter()
            .rev()
            .find(|(_, start)| *start < current)
            .or_else(|| users.first())
    } else {
        users
            .iter()
            .find(|(_, start)| *start > current)
            .or_else(|| users.last())
    };
    let Some((id, start)) = target else {
        return;
    };
    let id = *id;
    let max = self
        .scrollback
        .total_lines()
        .saturating_sub(self.page.max(1) as usize);
    if *start >= max {
        self.return_to_bottom();
    } else {
        self.leave_bottom_at(*start);
    }
    self.selection = Some(InteractionTarget::Member(id));
    if !self.follow {
        self.reveal(InteractionTarget::Member(id));
    }
}
```

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn jump_user_selects_the_landed_user() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.echo_user("user-one");
    finish_view_tool(&mut v, "c1", "bash", "ls");
    v.echo_user("user-two");
    let _ = v.draw();
    let user_one = entry_id_of(&v, |e| {
        matches!(e, TranscriptEntry::User { text, .. } if text == "user-one")
    });
    let user_two = entry_id_of(&v, |e| {
        matches!(e, TranscriptEntry::User { text, .. } if text == "user-two")
    });

    v.handle_crossterm(key_code(KeyCode::Tab));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_two)));
    v.handle_crossterm(key_code(KeyCode::Home));
    v.handle_crossterm(key(']'));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_two)));
    v.handle_crossterm(key('['));
    assert_eq!(v.selection, Some(InteractionTarget::Member(user_one)));
    v.draw().expect("box");
    let y = find_row(&v, "user-one").expect("user-one visible");
    assert_eq!(cell_symbol(&v, 0, y), "│");
    assert_eq!(cell_symbol(&v, box_right_x(&v), y), "│");
}
```

空列表：已有路径，不必新测。`scrollback_keys_navigate_fold_and_users` 底部的 `[`/`]` 滚动断言应继续过。跳转仍按 **scroll 偏移**，不按当前 `selection`（Home 之后 `]` 才从顶部往下找）。

- [ ] **Step 2: Run test to verify it fails**

```bash
cargo test -p nanobuild --lib -- jump_user_selects_the_landed_user --nocapture
```

Expected: FAIL（`[` 只滚 viewport，`selection` 仍停在 Tab 选中的那条，或 Home 之后不是 `user-one`）。

- [ ] **Step 3: Patch `jump_user` as above**

- [ ] **Step 4: Run tests to verify they pass**

```bash
cargo test -p nanobuild --lib -- jump_user_selects_the_landed_user scrollback_keys_navigate_fold_and_users tui::
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): select the user entry after turn jump"
```

---

## Spec coverage

| Spec | Task |
| --- | --- |
| User + Assistant 可选；System / Worked 不可选（entries 里先有这两条） | 1（已落地） |
| ↑↓ 顺序；Tab 选 viewport 底部可交互块 | 1（已落地） |
| 点击 User 正文选中；Enter 对普通 User 保持 `skill: None`；skill User 仍折叠 | 1（已落地） |
| 左右竖边在第 0 列和第 `width-1` 列；pad=2 / 1 / 0（7×24） | 2 |
| User / Assistant 可见每一行都画 `│`，无 `SELECT_BG`；无 `─` | 2 |
| 角画在相邻空隙行；第一条 User 上面没有空隙时不画到 header | 2 |
| 顶被裁用 `┆`，不画 `┌`；Tab 后再 End | 2 |
| Input 焦点不画框 | 2 |
| 工具无框、保留 `SELECT_BG` | 2 |
| skill User：标题和正文都进框，标题仍 `SELECT_BG` | 2 |
| 框颜色 `DIM` | 2 |
| `[`/`]` 按 scroll 跳完后选中该 User（不调用 `select_target`）；落地后是 `│` 不是 `'['` | 3（跳转已落地；chrome 断言在 Task 2 改） |
| 不改 wrap / README / 复制 / 折叠 Assistant | 全程不碰 |

## Notes for the implementer

- `draw_at` 的 `self.transcript_area` 在 `terminal.draw` **之后**才赋值。框的 y 必须用 `screen.transcript.y`。
- `select_target` 不适合 `jump_user` 收尾，见 Task 3。Spec 已改为写 `selection` + 条件 `reveal`。
- `[`/`]` 按 viewport `scroll` 跳，不按当前选中条。键名仍是方括号，框字符是 `┌│└` / `┆`。
- `wide_layout_leaves_gutter_and_rounded_input` 默认 Input 焦点，选中后的框测试不要改它。
- `selected_user_box_uses_dashed_when_head_scrolled_off` 必须 Tab 后再 End：Tab 的 `reveal` 会把长 User 的首行拉回视口。
- 现有 `message_selection_bracket_row` 只返回一行 `'['`，整框时删掉它，不要并存两套绘制。
