# TUI 浮窗叶子列与点窗外关闭 Implementation Plan

> **Status:** 已完成（`ebc4fcc` chrome → `418a9ed` search-focus → `0dd5da5` MCP indent → `ac6df22` click-outside）。

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** 四个浮窗（Skills / MCP / Resume / Help）共用 Codex 式 2 列符号槽：不可折叠叶子未选中留空、选中 `›` + 主题紫；点 `popup_area` 外关窗。

**Architecture:** 只改共享绘制函数 `modal_list_row_line`（四窗都走 `paint_modal_header` / `paint_modal_leaf`）。去掉叶子额外缩进和 `◆`。点窗外在已有 `handle_modal_click` 里对 `popup_area` 未命中调用 `close_modal()`，MouseUp 仍靠 `modal_pointer_capture` 不点穿。

**Tech Stack:** 现有 ratatui / crossterm；不新增 crate。颜色用 `BRANCH` `#C4B5FD`、`DIM` `#6A6A6A`、`SELECT_BG` `#242424`、`FG` `#E6E6E6`。

**Spec:** [2026-09-14-tui-modal-window-design.md](../specs/2026-09-14-tui-modal-window-design.md) §5.2、§5.5、§7、W11/W16/W17。

## Global Constraints

- 无 Tab、无 vim、无 footer 可点、无 embedded、无 Codex 两行叶子、无选中暖黄（不用 `WRITING`）。
- 不改 `SetSkillEnabled`、写盘、斜杠解析、Skill 名规范化、MCP 连接、会话删盘语义。
- `/model` `/copy` `/rewind` `/status` `/rename` `/queue` 底卡点窗外仍吞掉不关。
- `InputEvent` 不新增变体。点窗外 / `[X]` 关窗不发事件。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。测试：`cargo test -p nanobuild --lib --offline <filter>`。
- 每个任务单独提交；不要 `git add .`。
- crate 名是 `nanobuild`。
- **对齐断言必须用显示列宽，禁止 `str::find` 字节下标。** `›`（U+203A）和 `⌄`（U+2304）各 3 字节、1 列宽。`line_text` / `buffer_row` 拼接后 `find("Today A")` 在 `› Today A` 上是 `4`，在 `  Older C` 上是 `2`。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/modal_window.rs` | `ModalListRowKind::slot` + `modal_list_row_line` 符号槽/颜色 |
| `crates/nanobuild/src/tui/app.rs` | 四窗集成断言；MCP 工具行缩进；`handle_modal_click` 点窗外关窗 |

执行顺序：**T1 → T2 → T3**。T1 必须连同 `app.rs` 里三条 `◆` 断言一起改，避免中间 commit 红。

---

### Task 1: 共享行 chrome + 四窗 `◆` 断言

**Files:**
- Modify: `crates/nanobuild/src/tui/modal_window.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`（只改断言，不改 MCP 工具缩进、不改点击）

**Interfaces:**
- Consumes: 现有 `modal_list_row_line(label, right, width, selected, kind) -> Line`
- Produces: 同一签名。符号槽永远 2 列。`Leaf { collapsed: None }` 未选中 `"  "`、选中 `"› "`；组头 / MCP `Leaf { collapsed: Some(_) }` 仍 `"› "` / `"⌄ "`。选中叶子（含 MCP）的符号与标题用 `BRANCH`。未选中叶子标题 `DIM`。无额外 indent。删除 `MODAL_DIAMOND`。

**显示列辅助（写在 `modal_window.rs` tests 里，T2 的 TuiView 测试用格子 `x`）：**

```rust
    fn prefix_cols(line: &Line<'_>, title: &str) -> usize {
        let text = line_text(line);
        let i = text.find(title).expect("title");
        UnicodeWidthStr::width(&text[..i])
    }
```

- [x] **Step 1: 改失败单测（`modal_window.rs`）**

删除 `leaf_indents_diamond_and_right_aligns_meta` 和 `selected_row_fills_select_background`。保留 `header_uses_chevron_down_when_expanded_and_chevron_when_collapsed`。`expandable_leaf_uses_chevron_when_collapsed` 改成行首 `"› "` / `"⌄ "`（不再 `"  › "`）。新增：

```rust
    fn prefix_cols(line: &Line<'_>, title: &str) -> usize {
        let text = line_text(line);
        let i = text.find(title).expect("title");
        UnicodeWidthStr::width(&text[..i])
    }

    #[test]
    fn unselected_plain_leaf_reserves_caret_column_without_diamond() {
        let line = modal_list_row_line(
            "当前代码更新了什么",
            "36m ago",
            48,
            false,
            ModalListRowKind::Leaf { collapsed: None },
        );
        let text = line_text(&line);
        assert_eq!(prefix_cols(&line, "当前代码更新了什么"), 2, "{text:?}");
        assert!(!text.contains('◆'), "{text:?}");
        assert!(!text.contains(MODAL_CHEVRON), "{text:?}");
        assert!(text.trim_end().ends_with("36m ago"), "{text:?}");
        let title_span = line
            .spans
            .iter()
            .find(|span| span.content.contains("当前代码"))
            .expect("title span");
        assert_eq!(title_span.style.fg, Some(rgb(DIM)), "{title_span:?}");
    }

    #[test]
    fn selected_plain_leaf_uses_chevron_and_branch_purple() {
        let line = modal_list_row_line(
            "Alpha one",
            "just now",
            32,
            true,
            ModalListRowKind::Leaf { collapsed: None },
        );
        let text = line_text(&line);
        assert_eq!(prefix_cols(&line, "Alpha one"), 2, "{text:?}");
        assert!(text.contains(MODAL_CHEVRON), "{text:?}");
        assert_eq!(line.width(), 32);
        assert_eq!(line.style.bg, Some(rgb(SELECT_BG)), "{line:?}");
        let caret = line
            .spans
            .iter()
            .find(|span| span.content.contains(MODAL_CHEVRON))
            .expect("caret");
        let title = line
            .spans
            .iter()
            .find(|span| span.content.contains("Alpha"))
            .expect("title");
        assert_eq!(caret.style.fg, Some(rgb(BRANCH)), "{caret:?}");
        assert_eq!(title.style.fg, Some(rgb(BRANCH)), "{title:?}");
        let meta = line
            .spans
            .iter()
            .find(|span| span.content.contains("just now"))
            .expect("meta");
        assert_eq!(meta.style.fg, Some(rgb(DIM)), "{meta:?}");
    }

    #[test]
    fn header_and_leaf_titles_share_column() {
        let header = modal_list_row_line(
            "Today (1)",
            "",
            40,
            false,
            ModalListRowKind::Header { collapsed: false },
        );
        let unselected = modal_list_row_line(
            "Today A",
            "just now",
            40,
            false,
            ModalListRowKind::Leaf { collapsed: None },
        );
        let selected = modal_list_row_line(
            "Today A",
            "just now",
            40,
            true,
            ModalListRowKind::Leaf { collapsed: None },
        );
        assert_eq!(prefix_cols(&header, "Today (1)"), 2);
        assert_eq!(prefix_cols(&unselected, "Today A"), 2);
        assert_eq!(prefix_cols(&selected, "Today A"), 2);
    }

    #[test]
    fn selected_header_keeps_fold_glyph() {
        let line = modal_list_row_line(
            "Today (1)",
            "",
            40,
            true,
            ModalListRowKind::Header { collapsed: false },
        );
        assert!(
            line_text(&line).starts_with("⌄ "),
            "{}",
            line_text(&line)
        );
    }

    #[test]
    fn selected_expandable_leaf_keeps_fold_glyph_in_branch_purple() {
        let line = modal_list_row_line(
            "docs",
            "ready · 2 tools",
            40,
            true,
            ModalListRowKind::Leaf {
                collapsed: Some(true),
            },
        );
        assert_eq!(prefix_cols(&line, "docs"), 2);
        assert!(line_text(&line).contains(MODAL_CHEVRON), "{}", line_text(&line));
        let caret = line
            .spans
            .iter()
            .find(|span| span.content.contains(MODAL_CHEVRON))
            .expect("caret");
        let title = line
            .spans
            .iter()
            .find(|span| span.content.contains("docs"))
            .expect("title");
        assert_eq!(caret.style.fg, Some(rgb(BRANCH)));
        assert_eq!(title.style.fg, Some(rgb(BRANCH)));
    }
```

`expandable_leaf_uses_chevron_when_collapsed`：

```rust
        assert!(line_text(&line).starts_with("› "), "{}", line_text(&line));
        assert_eq!(prefix_cols(&line, "docs"), 2);
        // open:
        assert!(line_text(&open).starts_with("⌄ "), "{}", line_text(&open));
```

同时改 `app.rs` 三条会红的断言（产品代码仍未改，这些测试现在就该红）：

- `resume_modal_uses_grok_row_chrome` 改名为 `resume_modal_uses_caret_column_leaves`。不要 `popup_has("  ◆ Today A")`，不要 `!popup_has("›")`。选中叶子（Today A，打开后第一条叶子）符号槽是 `›`；未选中 Older C 标题与 Today A **同一格子列**。用下面的 `popup_col_of`（放在 `app.rs` tests 里，T2/T3 复用）：

```rust
    fn popup_col_of(v: &TuiView, y: u16, needle: &str) -> u16 {
        let popup = v.modal_chrome.popup_area.expect("popup");
        let buf = v.test_backend().buffer();
        for x in popup.x..popup.right() {
            let mut s = String::new();
            for col in x..popup.right() {
                s.push_str(buf[(col, y)].symbol());
            }
            if s.starts_with(needle) {
                return x;
            }
        }
        panic!("needle {needle:?} not found as a cell-prefix on y={y}");
    }
```

```rust
        assert!(popup_has(&v, "⌄"), "expanded headers use ⌄\n{}", v.test_backend());
        assert!(!popup_has(&v, "◆"), "no diamond\n{}", v.test_backend());
        let today_y = find_row(&v, "Today A").expect("today");
        let older_y = find_row(&v, "Older C").expect("older");
        assert_eq!(
            popup_col_of(&v, today_y, "Today A"),
            popup_col_of(&v, older_y, "Older C"),
            "titles must share a column\n{}\n{}",
            buffer_row(&v, today_y),
            buffer_row(&v, older_y)
        );
        let today_x = popup_col_of(&v, today_y, "Today A");
        assert_eq!(
            v.test_backend().buffer()[(today_x.saturating_sub(2), today_y)].symbol(),
            MODAL_CHEVRON,
            "selected leaf caret two cols left of title\n{}",
            buffer_row(&v, today_y)
        );
```

`app.rs` tests 若不便 `use super::MODAL_CHEVRON`，写 `"\u{203A}"`。

- `help_modal_leaves_use_diamond_not_caret` 改名为 `help_modal_plain_leaves_use_caret_slot`：`!popup_has("◆")` 且 `popup_has("›")`（打开后第一片叶子选中）。
- `skills_modal_puts_source_in_right_column`：删掉 `popup_has("◆")`，改成 `!popup_has("◆")`；右侧栏断言保留。

- [x] **Step 2: 跑测确认失败**

Run:

```bash
cargo test -p nanobuild --lib --offline -- unselected_plain_leaf_reserves_caret_column_without_diamond selected_plain_leaf_uses_chevron_and_branch_purple header_and_leaf_titles_share_column selected_header_keeps_fold_glyph selected_expandable_leaf_keeps_fold_glyph_in_branch_purple expandable_leaf_uses_chevron_when_collapsed resume_modal_uses_caret_column_leaves help_modal_plain_leaves_use_caret_slot skills_modal_puts_source_in_right_column -- --nocapture
```

Expected: 新 unit tests FAIL（仍是 `◆` / 叶子标题在 4 列）。`selected_header_keeps_fold_glyph` 可能已 PASS。三条 `app.rs` 测试 FAIL（仍有 `◆` 或找不到 `›` 在标题左侧两列）。

- [x] **Step 3: 最小实现（只动 `modal_window.rs` 产品代码）**

```rust
impl ModalListRowKind {
    fn slot(self, selected: bool) -> &'static str {
        match self {
            Self::Header { collapsed: true }
            | Self::Leaf {
                collapsed: Some(true),
            } => "› ",
            Self::Header { collapsed: false }
            | Self::Leaf {
                collapsed: Some(false),
            } => "⌄ ",
            Self::Leaf { collapsed: None } if selected => "› ",
            Self::Leaf { collapsed: None } => "  ",
        }
    }

    fn is_header(self) -> bool {
        matches!(self, Self::Header { .. })
    }
}
```

删除 `MODAL_DIAMOND` 常量和 `indent` / 旧 `glyph`。

`modal_list_row_line`：

```rust
    let slot = kind.slot(selected);
    let prefix_width = UnicodeWidthStr::width(slot);
    let trailing_pad = 1usize;
    let content_width = width.saturating_sub(prefix_width.saturating_add(trailing_pad));
    // truncate_ellipsis 与今日相同

    let (glyph_style, label_style) = if kind.is_header() {
        (
            Style::default().fg(rgb(DIM)),
            if selected {
                Style::default().fg(rgb(FG)).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(rgb(DIM)).add_modifier(Modifier::BOLD)
            },
        )
    } else if selected {
        let purple = Style::default()
            .fg(rgb(BRANCH))
            .add_modifier(Modifier::BOLD);
        (purple, purple)
    } else {
        (
            Style::default().fg(rgb(DIM)),
            Style::default().fg(rgb(DIM)),
        )
    };
    let right_style = Style::default().fg(rgb(DIM));
    let mut spans = Vec::new();
    spans.push(Span::styled(slot.to_string(), glyph_style));
    spans.push(Span::styled(label_shown.clone(), label_style));
    // gap + right 与今日相同；selected 时 pad 满宽 + patch SELECT_BG（只设 bg）
```

不要给叶子再加 indent。`patch_style(Style::default().bg(rgb(SELECT_BG)))` 的 `fg` 是 `None`，不会冲掉 span 的 `BRANCH`。

- [x] **Step 4: 跑测确认通过**

Run: 同 Step 2。Expected: PASS。

再跑：

```bash
cargo test -p nanobuild --lib --offline -- modal_ resume_modal skills_modal help_modal mcps_server_row --quiet
```

Expected: 上述全绿。MCP 工具行缩进仍是 6 空格，T2 再改；本任务不要为此改产品代码。

- [x] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/modal_window.rs crates/nanobuild/src/tui/app.rs
git commit -m "$(cat <<'EOF'
fix(tui): align modal leaf chrome with Codex caret column

Unselected plain leaves reserve a two-column slot instead of ◆.
Selected leaves use › and BRANCH purple on SELECT_BG.
EOF
)"
```

---

### Task 2: MCP 工具行缩进

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（`render_mcps_modal` 工具行；`mcps_server_row_uses_chevron_until_tools_expand`）

**Interfaces:**
- Consumes: T1 的 2 列符号槽（服务器标题从列 2 起）
- Produces: 工具行 `"    {tool}"`（空槽 2 + 标题列再缩 2）。不画 `›`/`◆`。

- [x] **Step 1: 给 MCP 测试补工具行列断言**

在 `mcps_server_row_uses_chevron_until_tools_expand` 展开后追加（`popup_col_of` 已在 T1 加入）：

```rust
        let echo_y = find_row(&v, "echo").expect("tool");
        let docs_y = find_row(&v, "docs").expect("server");
        let echo_x = popup_col_of(&v, echo_y, "echo");
        let docs_x = popup_col_of(&v, docs_y, "docs");
        assert_eq!(echo_x, docs_x + 2, "tools indent two cols under the title\n{}\n{}", buffer_row(&v, docs_y), buffer_row(&v, echo_y));
        let echo_row = buffer_row(&v, echo_y);
        assert!(!echo_row.contains('›') && !echo_row.contains('⌄') && !echo_row.contains('◆'), "{echo_row:?}");
```

- [x] **Step 2: 跑测确认失败**

Run:

```bash
cargo test -p nanobuild --lib --offline -- mcps_server_row_uses_chevron_until_tools_expand -- --nocapture
```

Expected: FAIL，`echo_x` 比 `docs_x + 2` 更大（今日 6 空格相对新的标题列偏右 2）。

- [x] **Step 3: 最小实现**

`render_mcps_modal`：

```rust
                    let extras: Vec<String> = if server.tools.is_empty() {
                        vec!["    no tools".into()]
                    } else {
                        server
                            .tools
                            .iter()
                            .map(|tool| format!("    {tool}"))
                            .collect()
                    };
```

- [x] **Step 4: 跑测确认通过**

Run: 同 Step 2，再 `cargo test -p nanobuild --lib --offline -- mcps_ --quiet`。Expected: PASS。

- [x] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "$(cat <<'EOF'
fix(tui): indent MCP tool rows under the modal title column
EOF
)"
```

---

### Task 3: 点窗外关窗

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（`handle_modal_click`；鼠标测试）

**Interfaces:**
- Consumes: 现有 `close_modal()`、`modal_chrome.popup_area`、`modal_pointer_capture`（`close_modal` **不清** capture）
- Produces: 左键点在 `popup_area` 外时 `close_modal()`。窗内（边框、标题、底栏、搜索栏）不关。`/copy` 等底卡不变。

**点击坐标（唯一写法）：** 先画一帧，`let popup = ...popup_area.expect("popup"); assert!(popup.x > 0 && popup.y > 0, "{}", v.test_backend());` 然后 `mouse_down(0, 0)`。不要用 `popup.x.saturating_sub(1)`。

- [x] **Step 1: 写失败测试**

删除或改写 `help_overlay_swallows_clicks_outside_the_card`，避免与新行为矛盾。

```rust
    #[test]
    fn help_modal_click_outside_closes_without_selecting_scrollback() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_clickable_bash(&mut v);
        assert!(v.set_help_overlay(Some(HelpOverlay {
            session_id: "sess-1".into(),
            selected: 0,
        })));
        let _ = v.draw();
        let popup = v.modal_chrome.popup_area.expect("popup");
        let (col, row) = v
            .header_hits
            .first()
            .map(|(_, rect)| (rect.x, rect.y))
            .expect("tool header hit");
        assert!(row < popup.y, "click must be above the modal");
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
        assert!(v.help.is_none(), "click outside must close");
        assert_eq!(v.focus, Focus::Input);
        assert!(v.selection.is_none());
    }

    #[test]
    fn resume_modal_click_inside_padding_does_not_close() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_session_picker(Some(&resume_entries()));
        let _ = v.draw();
        let popup = v.modal_chrome.popup_area.expect("popup");
        assert!(v
            .handle_crossterm(mouse_down(popup.x + 2, popup.y + 1))
            .is_none());
        assert!(v.session_picker.is_some());
    }

    #[test]
    fn skills_modal_click_outside_closes_even_while_searching() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.set_skills_overlay(Some(SkillsOverlay {
            items: vec![overlay_item(
                overlay_skill(true, true),
                SkillModalGroup::Project
            )],
            selected: 0,
        })));
        assert!(v.handle_crossterm(key('/')).is_none());
        let _ = v.draw();
        let popup = v.modal_chrome.popup_area.expect("popup");
        assert!(
            popup.x > 0 && popup.y > 0,
            "need a cell outside the popup\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(mouse_down(0, 0)).is_none());
        assert!(!v.skills_overlay_is_open());
    }

    #[test]
    fn resume_modal_click_outside_closes_pending_delete() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_session_picker(Some(&resume_entries()));
        assert!(v.handle_crossterm(key('d')).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Delete this session?"));
        let popup = v.modal_chrome.popup_area.expect("popup");
        assert!(popup.x > 0 && popup.y > 0, "{}", v.test_backend());
        assert!(v.handle_crossterm(mouse_down(0, 0)).is_none());
        assert!(v.session_picker.is_none());
    }
```

- [x] **Step 2: 跑测确认失败**

Run:

```bash
cargo test -p nanobuild --lib --offline -- help_modal_click_outside_closes_without_selecting_scrollback resume_modal_click_inside_padding_does_not_close skills_modal_click_outside_closes_even_while_searching resume_modal_click_outside_closes_pending_delete -- --nocapture
```

Expected: 三条关窗测试 FAIL（窗仍开着）。`resume_modal_click_inside_padding_does_not_close` 已 PASS。

- [x] **Step 3: 最小实现**

`handle_modal_click` 在 `popup_area` 未包含 `pos` 时：

```rust
        if self
            .modal_chrome
            .popup_area
            .is_some_and(|rect| rect.contains(pos))
        {
            // 现有点行 / 点组头
            return None;
        }
        self.close_modal();
        None
```

函数开头的 `self.modal_pointer_capture = true;` 保留。不要发 `InputEvent`。

- [x] **Step 4: 跑测确认通过**

Run: 同 Step 2。再跑：

```bash
cargo test -p nanobuild --lib --offline --quiet
```

Expected: 全绿。`copy`/`status`/`model` 的 click-outside 测试仍开着那些叠层。无 `dead_code`（`MODAL_DIAMOND` 已在 T1 删除）。

- [x] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "$(cat <<'EOF'
fix(tui): close modal windows on click outside

Clicking outside popup_area dismisses Skills, MCP, Resume, and Help
without sending the click through to the transcript.
EOF
)"
```

---

## Self-Review

**Spec coverage**

| Spec | Task |
| --- | --- |
| §5.2 2 列符号槽、无 `◆`、未选中 `DIM`、选中 `›`+`BRANCH`+`SELECT_BG` | T1 |
| 组头选中不换符 | T1 |
| 选中 MCP 开合符保留且同标题 `BRANCH` | T1 `selected_expandable_leaf_keeps_fold_glyph_in_branch_purple` |
| 标题列对齐（显示宽度，非字节） | T1 `prefix_cols` / T1 `popup_col_of` |
| 工具行空槽 + 再缩 2 | T2 |
| 点窗外关窗、不点穿、窗内不关、搜索中也关、武装删除也关 | T3 |
| 底卡点窗外不关 | T3 全量回归 |
| W16 / W17 | T1+T2 |
| W11 | T3 |

**审核意见落地：** UTF-8 列宽、T3 唯一坐标 `(0,0)`、T1 带上 `app.rs` 的 `◆` 断言以免中间红、MCP 选中符 `BRANCH` 已写入 spec。
