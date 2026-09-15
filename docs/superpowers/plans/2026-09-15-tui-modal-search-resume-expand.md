# TUI Type to search / Skills [disabled] / Resume 展开 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** 四张浮窗空搜索改为暗色 `Type to search` 并在搜索下加 `─`；Skills 开着无徽章、关掉画 `[disabled]`，路径+描述跟在标题后；Resume 去掉时间分组，选中会话 `←`/`→` 展开 Codex 详情。

**Architecture:** 搜索占位和分割线走共用 chrome。行 painter 增加 FollowTitle 与可选徽章 span。Resume 用无组头的 `visible_rows`；展开状态和 Conversation 缓存在 `SessionPickerState`。jsonl 元数据与尾扫预览放在 `chat` crate，TUI 只负责画和键。

**Tech Stack:** 现有 ratatui / chrono；不新增 crate。颜色：`FG` `#E6E6E6`、`DIM` `#6A6A6A`、`BRANCH` `#C4B5FD`、`SELECT_BG` `#242424`、`ACCENT_ERROR` `#DC5A64`。

**Spec:** [2026-09-14-tui-modal-window-design.md](../specs/2026-09-14-tui-modal-window-design.md) §4.4、§5、W3、W6、W19、W20。

## Global Constraints

- 无 Tab、无 vim、无 footer 可点、无 embedded、无 Codex Filter/Status/Sort、无 Ctrl+E、无 nerd ``、无 Assistant markdown 渲染器、无选中暖黄（不用 `WRITING`）。
- 不改 `SetSkillEnabled`、写盘、斜杠解析、Skill 名规范化、MCP 连接、会话删盘语义。
- 不改 `InputEvent`。点窗外 / `[X]` / Esc 分层关窗不变。
- 打开即可过滤；空 `/` 仍只聚焦。`e` 进搜索，不展开。
- Resume Enter 仍 resume。点叶子只选中，不展开。
- Conversation「6」是消息条数。jsonl 尾扫 1 MiB。`Metadata::created()` 失败画 `-`，不用 Linux ctime。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。测试：`cargo test -p nanobuild --lib --offline <filter>`；chat crate 测：`cargo test -p chat --lib --offline <filter>`。
- 每个任务单独提交；不要 `git add .`。
- crate 名是 `nanobuild` 和 `chat`。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/modal_window.rs` | `Type to search`、分割线、行 painter 的 FollowTitle / 徽章 |
| `crates/nanobuild/src/tui/modal_list.rs` | `visible_rows` 可跳过组头 |
| `crates/nanobuild/src/tui/app.rs` | 四窗 layout；Skills 列；Resume 扁平与展开绘制/键/命中 |
| `crates/nanobuild/src/extensions_ui.rs` | `skill_modal_badge`；Resume 时间/字段格式化；删除 TUI 对年龄组的依赖 |
| `crates/nanobuild/src/session_ui.rs` | `SessionPickerEntry` 增加 id / created_at / git_branch |
| `crates/chat/src/session_preview.rs` | 会话 id、created_at、git_branch 扫描；Conversation 尾扫 |
| `crates/chat/src/lib.rs` | 导出新类型与函数 |
| `README.md` / `README.zh-CN.md` | `/skills` 徽章文案、`/resume` 可展开 |

执行顺序：**T1 → T2 → T3 → T4 → T5**（后一个依赖前一个的 painter / 扁平列表）。

---

### Task 1: `Type to search` + 搜索栏下分割线

**Files:**
- Modify: `crates/nanobuild/src/tui/modal_window.rs`（`render_search_bar` 占位；新增 `paint_search_divider`、`modal_search_stack`）
- Modify: `crates/nanobuild/src/tui/app.rs`（四张窗 content：搜索 → 分割线 → 列表；`help_list_view_rows` / `skills_list_view_rows` / `mcps_list_view_rows` / `resume_list_view_rows` 各多减 1 行）
- Test: 同文件现有 `search_bar_*` 与 `help_modal_is_centered_and_not_a_bottom_card`、`resume_picker_overlays_history_and_emits_selected_path`、skills 搜索占位测试

**Interfaces:**
- Consumes: 现有 `paint_search_bar(frame, area, query, active)`
- Produces:
  - `pub fn paint_search_divider(buf: &mut Buffer, area: Rect)`
  - `pub fn modal_search_stack(content: Rect, extra_top: u16) -> Option<(Rect, Rect, Rect)>`  
    返回 `(search, divider, list)`。`extra_top`：Help 字幕占 1，其余 0。高度不够则 `None`。
- 空未聚焦占位字符串必须是 `" Type to search"`（前导空格）。聚焦/有查询仍是 `" search: "`。

- [ ] **Step 1: 改失败单测（占位 + 分割线）**

在 `modal_window.rs` tests 里把 `search_bar_paints_reversed_cursor_when_active_and_empty` 的 `"/ to search"` 断言保持「聚焦时没有占位」，并新增：

```rust
    #[test]
    fn search_bar_placeholder_is_type_to_search() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 1));
        let pos = render_search_bar(&mut buf, Rect::new(0, 0, 40, 1), "", false);
        assert!(pos.is_none());
        let mut row = String::new();
        for x in 0..40 {
            row.push_str(buf[(x, 0)].symbol());
        }
        assert!(row.contains("Type to search"), "{row:?}");
        assert!(!row.contains("/ to search"), "{row:?}");
        assert_eq!(buf[(1, 0)].fg, rgb(DIM));
    }

    #[test]
    fn search_divider_fills_row_with_dim_box_drawing() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        paint_search_divider(&mut buf, Rect::new(0, 0, 8, 1));
        for x in 0..8 {
            assert_eq!(buf[(x, 0)].symbol(), "─", "x={x}");
            assert_eq!(buf[(x, 0)].fg, rgb(DIM), "x={x}");
        }
    }

    #[test]
    fn modal_search_stack_puts_divider_between_search_and_list() {
        let content = Rect::new(2, 4, 20, 10);
        let (search, divider, list) =
            modal_search_stack(content, 0).expect("stack");
        assert_eq!(search, Rect::new(2, 4, 20, 1));
        assert_eq!(divider, Rect::new(2, 5, 20, 1));
        assert_eq!(list, Rect::new(2, 6, 20, 8));
        let (search, divider, list) =
            modal_search_stack(content, 1).expect("help");
        assert_eq!(search.y, 5);
        assert_eq!(divider.y, 6);
        assert_eq!(list.y, 7);
        assert_eq!(list.height, 7);
    }
```

把 `app.rs` 里所有 `buffer_has(&v, "/ to search")` 改成 `buffer_has(&v, "Type to search")`（至少：`help_modal_is_centered_and_not_a_bottom_card`、`resume_picker_overlays_history_and_emits_selected_path`、skills 打开占位、`skills_modal_esc_after_slash_unfocuses_search_without_closing`）。聚焦断言继续用 `!buffer_has(..., "/ to search")` 且 `!buffer_has(..., "Type to search")`。

在 `help_modal_is_centered_and_not_a_bottom_card` 末尾加：搜索行下一行是 `─`：

```rust
        let search_y = find_row(&v, "Type to search").expect("search");
        let buf = v.test_backend().buffer();
        let popup = v.modal_chrome.popup_area.expect("popup");
        let divider_y = search_y + 1;
        assert!(
            (popup.x + 1..popup.right().saturating_sub(1))
                .any(|x| buf[(x, divider_y)].symbol() == "─"),
            "search must sit on a divider\n{}",
            v.test_backend()
        );
```

- [ ] **Step 2: 跑测试，确认 RED**

Run: `cargo test -p nanobuild --lib --offline search_bar_placeholder_is_type_to_search search_divider_fills_row_with_dim_box_drawing modal_search_stack_puts_divider_between_search_and_list -- --nocapture`

Expected: FAIL，`paint_search_divider` / `modal_search_stack` 未定义，或占位仍是 ` / to search`。

- [ ] **Step 3: 最小实现**

`render_search_bar` 把 `" / to search"` 换成 `" Type to search"`。

```rust
pub fn paint_search_divider(buf: &mut Buffer, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let style = Style::default().fg(rgb(DIM));
    for x in area.x..area.right() {
        if let Some(cell) = buf.cell_mut((x, area.y)) {
            cell.set_symbol("─");
            cell.set_style(style);
        }
    }
}

pub fn modal_search_stack(content: Rect, extra_top: u16) -> Option<(Rect, Rect, Rect)> {
    let y0 = content.y.saturating_add(extra_top);
    if y0 >= content.bottom() || content.width == 0 {
        return None;
    }
    let search = Rect {
        x: content.x,
        y: y0,
        width: content.width,
        height: 1,
    };
    let divider_y = y0.saturating_add(1);
    if divider_y >= content.bottom() {
        return None;
    }
    let divider = Rect {
        x: content.x,
        y: divider_y,
        width: content.width,
        height: 1,
    };
    let list_y = divider_y.saturating_add(1);
    if list_y >= content.bottom() {
        return None;
    }
    Some((
        search,
        divider,
        Rect {
            x: content.x,
            y: list_y,
            width: content.width,
            height: content.bottom().saturating_sub(list_y),
        },
    ))
}
```

四张窗：Help 先画字幕，再 `modal_search_stack(content, 1)`；Skills / MCP / Resume 用 `extra_top = 0`。`paint_search_bar` 画 search，`paint_search_divider(frame.buffer_mut(), divider)` 画线，列表用返回的 `list`。

`help_list_view_rows`：`content_h.saturating_sub(3)`（字幕+搜索+分割线）。另外三张：`saturating_sub(2)`（搜索+分割线）。

- [ ] **Step 4: 跑测试，确认 GREEN**

Run: `cargo test -p nanobuild --lib --offline search_bar_placeholder_is_type_to_search search_divider_fills_row_with_dim_box_drawing modal_search_stack_puts_divider_between_search_and_list help_modal_is_centered_and_not_a_bottom_card resume_picker_overlays_history_and_emits_selected_path skills_modal_esc_after_slash_unfocuses_search_without_closing -- --nocapture`

Expected: PASS。再跑 `cargo test -p nanobuild --lib --offline` 修仍断言 `/ to search` 的测试。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/modal_window.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): use Type to search and a divider under the modal search bar"
```

---

### Task 2: Skills `[disabled]` + FollowTitle 右栏

**Files:**
- Modify: `crates/nanobuild/src/tui/modal_window.rs`（`ModalListRightAlign`、`ModalListBadge`、`modal_list_row_line_with`）
- Modify: `crates/nanobuild/src/extensions_ui.rs`（新增 `skill_modal_badge`；**不要**改 `skill_badge`，回退表格仍是 `user/model`）
- Modify: `crates/nanobuild/src/tui/app.rs`（`paint_modal_leaf` 增加 align/badge/dim_label；`skills_skill_columns` 不再把徽章编进 label）
- Modify: `README.md`、`README.zh-CN.md`（`/skills` 列表说明：开着无徽章，关掉 `[disabled]`；不要写 `enabled`）

**Interfaces:**
- Consumes: 现有 `modal_list_row_line(label, right, width, selected, kind) -> Line`（保持签名，内部转发给 `*_with`，`Trailing`、无徽章、`dim_label=false`）
- Produces:
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModalListRightAlign {
    Trailing,
    FollowTitle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModalListBadge {
    pub text: &'static str,
    pub fg: (u8, u8, u8),
}

pub fn modal_list_row_line_with(
    label: &str,
    right: &str,
    width: usize,
    selected: bool,
    kind: ModalListRowKind,
    align: ModalListRightAlign,
    badge: Option<ModalListBadge>,
    dim_label: bool,
) -> Line<'static>;

pub fn skill_modal_badge(skill: &SkillInfo) -> Option<&'static str>;
// enabled → None；disabled → Some("[disabled]")
```

- [ ] **Step 1: 改失败单测**

`extensions_ui.rs`：

```rust
    #[test]
    fn skill_modal_badge_only_marks_disabled() {
        let mut skill = SkillInfo {
            name: "catchup".into(),
            description: "d".into(),
            path: PathBuf::from("/tmp/catchup/SKILL.md"),
            base_directory: PathBuf::from("/tmp/catchup"),
            source: "/tmp".into(),
            hash: "h".into(),
            enabled: true,
            user_invocable: true,
            disable_model_invocation: false,
            argument_hint: None,
        };
        assert_eq!(skill_modal_badge(&skill), None);
        skill.enabled = false;
        assert_eq!(skill_modal_badge(&skill), Some("[disabled]"));
        skill.user_invocable = false;
        skill.disable_model_invocation = true;
        assert_eq!(skill_modal_badge(&skill), Some("[disabled]"));
    }
```

`format_skills_status_uses_kind_labels_and_relative_paths` **继续**断言 `user/model`（回退表）。

`modal_window.rs`：

```rust
    #[test]
    fn follow_title_puts_right_column_after_label_not_at_edge() {
        let line = modal_list_row_line_with(
            "codebase-memory",
            "~/.agents/skills  Use the graph",
            80,
            false,
            ModalListRowKind::Leaf { collapsed: None },
            ModalListRightAlign::FollowTitle,
            None,
            false,
        );
        let path_col = prefix_cols(&line, "~/.agents/skills");
        let name_col = prefix_cols(&line, "codebase-memory");
        assert_eq!(
            path_col,
            name_col + UnicodeWidthStr::width("codebase-memory  "),
            "{}",
            line_text(&line)
        );
        assert!(path_col + 20 < 79, "must not right-align: {}", line_text(&line));
    }

    #[test]
    fn disabled_unselected_skill_dims_name_and_paints_error_badge() {
        let line = modal_list_row_line_with(
            "catchup",
            "~/.agents/skills",
            60,
            false,
            ModalListRowKind::Leaf { collapsed: None },
            ModalListRightAlign::FollowTitle,
            Some(ModalListBadge {
                text: "[disabled]",
                fg: ACCENT_ERROR,
            }),
            true,
        );
        let name = line
            .spans
            .iter()
            .find(|span| span.content.contains("catchup"))
            .expect("name");
        assert_eq!(name.style.fg, Some(rgb(DIM)), "{name:?}");
        let badge = line
            .spans
            .iter()
            .find(|span| span.content.contains("[disabled]"))
            .expect("badge");
        assert_eq!(badge.style.fg, Some(rgb(ACCENT_ERROR)), "{badge:?}");
        assert!(
            !line_text(&line).contains("enabled"),
            "{}",
            line_text(&line)
        );
    }

    #[test]
    fn disabled_selected_skill_keeps_error_badge_and_purple_title() {
        let line = modal_list_row_line_with(
            "catchup",
            "~/.agents/skills",
            60,
            true,
            ModalListRowKind::Leaf { collapsed: None },
            ModalListRightAlign::FollowTitle,
            Some(ModalListBadge {
                text: "[disabled]",
                fg: ACCENT_ERROR,
            }),
            false,
        );
        assert!(line_text(&line).starts_with("› "), "{}", line_text(&line));
        let name = line
            .spans
            .iter()
            .find(|span| span.content.contains("catchup"))
            .expect("name");
        assert_eq!(name.style.fg, Some(rgb(BRANCH)), "{name:?}");
        let badge = line
            .spans
            .iter()
            .find(|span| span.content.contains("[disabled]"))
            .expect("badge");
        assert_eq!(badge.style.fg, Some(rgb(ACCENT_ERROR)), "{badge:?}");
        assert_eq!(line.style.bg, Some(rgb(SELECT_BG)), "{line:?}");
    }
```

`app.rs` 加：

```rust
    #[test]
    fn skills_modal_hides_eligibility_and_marks_disabled() {
        let mut enabled = overlay_skill(true, true);
        enabled.name = "codebase-memory".into();
        let mut disabled = overlay_skill(true, true);
        disabled.name = "catchup".into();
        disabled.enabled = false;
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.set_skills_overlay(Some(SkillsOverlay {
            items: vec![
                overlay_item(enabled, SkillModalGroup::User),
                overlay_item(disabled, SkillModalGroup::User),
            ],
            selected: 0,
        })));
        let _ = v.draw();
        assert!(buffer_has(&v, "codebase-memory"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "user/model"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "enabled"), "{}", v.test_backend());
        assert!(buffer_has(&v, "[disabled]"), "{}", v.test_backend());
        assert!(buffer_has(&v, "catchup"), "{}", v.test_backend());
    }
```

`modal_window.rs` 顶部 `use super::{..., ACCENT_ERROR}`。

- [ ] **Step 2: 跑测试，确认 RED**

Run: `cargo test -p nanobuild --lib --offline skill_modal_badge_only_marks_disabled follow_title_puts_right_column_after_label_not_at_edge disabled_unselected_skill_dims_name_and_paints_error_badge disabled_selected_skill_keeps_error_badge_and_purple_title skills_modal_hides_eligibility_and_marks_disabled -- --nocapture`

Expected: FAIL，新函数未定义。

- [ ] **Step 3: 最小实现**

`skill_modal_badge`：`if !skill.enabled { Some("[disabled]") } else { None }`。

`modal_list_row_line_with`：

- 符号槽仍按 `kind.slot(selected)`。
- 标题色：`dim_label && !selected` → `DIM`；组头 → 现逻辑；选中叶子 → `BRANCH`+bold；否则 `FG`。
- 徽章：label 后 1 格空格 + `badge.text`，`fg` 用传入色（选中也不改成紫）。徽章宽度计入 `used`。
- `FollowTitle`：`gap = 2`，右栏紧跟 `used + 2`，不要 `width - trailing_pad - right_w`。
- `Trailing`：保持今日贴右。
- 选中：`pad` 到 `width` 再 `patch_style` `SELECT_BG`（FollowTitle 也通栏）。

`paint_modal_leaf` 增加三个参数并转发给 `modal_list_row_line_with`。Skills skill 行：`FollowTitle`，`badge` 来自 `skill_modal_badge`，`dim_label = badge.is_some() && !selected`。诊断行：`FollowTitle`，无徽章。Resume / MCP / Help 叶子仍 `Trailing`、无徽章。

`skills_skill_columns` 只返回 `(skill.name, right)`，不要把徽章拼进 name。

README：把 “user/model eligibility” 改成关掉显示 `[disabled]`，开着不画徽章。不要写 `enabled` 作为行上徽章。

- [ ] **Step 4: 跑测试，确认 GREEN**

Run: `cargo test -p nanobuild --lib --offline skill_modal_badge follow_title_puts disabled_unselected_skill disabled_selected_skill skills_modal_hides_eligibility format_skills_status_uses_kind -- --nocapture`

Expected: PASS。`format_skills_status` 仍含 `user/model`。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/modal_window.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/extensions_ui.rs README.md README.zh-CN.md
git commit -m "feat(tui): show [disabled] on skills and left-align the description"
```

---

### Task 3: Resume 去掉 Today / This week / Older

**Files:**
- Modify: `crates/nanobuild/src/tui/modal_list.rs`（`visible_rows_ex(..., headers: bool)`）
- Modify: `crates/nanobuild/src/tui/app.rs`（`prepare_resume_modal` / `resume_modal_groups` 单组平铺；绘制与键用 `headers: false`；改 `resume_picker_groups_today_and_older`、`resume_modal_uses_caret_column_leaves`）
- Modify: `crates/nanobuild/src/extensions_ui.rs`（TUI 不再调用 `resume_age_group` / `resume_group_header`；若无引用则删除这两个函数、`ResumeAgeGroup` 及其测试）

**Interfaces:**
- Consumes: 现有 `visible_rows(groups, state)`
- Produces:
```rust
pub fn visible_rows(groups: &[ModalGroup<'_>], state: &ModalListState) -> Vec<VisibleRow> {
    visible_rows_ex(groups, state, true)
}
pub fn visible_rows_ex(
    groups: &[ModalGroup<'_>],
    state: &ModalListState,
    headers: bool,
) -> Vec<VisibleRow>;
```
`headers == false` 时不 push `VisibleRow::Header`，只 push 命中的叶子（`group_id` 仍写组 id，可固定 `"sessions"`）。

Resume 单组：`id: "sessions"`，`label: ""`（反正不画），items 按 `state.entries` 原序（已是 mtime 新→旧）。

- [ ] **Step 1: 改失败单测**

把 `resume_picker_groups_today_and_older` 改成：

```rust
    #[test]
    fn resume_picker_is_flat_mtime_list_without_age_headers() {
        let now = std::time::SystemTime::now();
        let mut today_a = picker_entry("/tmp/t1.jsonl", "Today A", "just now");
        today_a.modified = now;
        let mut today_b = picker_entry("/tmp/t2.jsonl", "Today B", "just now");
        today_b.modified = now;
        let mut older = picker_entry("/tmp/old.jsonl", "Older C", "8d ago");
        older.modified = now - Duration::from_secs(8 * 86400);
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_session_picker(Some(&[today_a, today_b, older]));
        let _ = v.draw();
        assert!(!buffer_has(&v, "Today ("), "{}", v.test_backend());
        assert!(!buffer_has(&v, "This week"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "Older ("), "{}", v.test_backend());
        assert!(buffer_has(&v, "Today A"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Older C"), "{}", v.test_backend());
        let first = find_row(&v, "Today A").expect("first leaf");
        let second = find_row(&v, "Today B").expect("second");
        let third = find_row(&v, "Older C").expect("third");
        assert!(first < second && second < third, "mtime order");
    }
```

`resume_picker_overlays_history_and_emits_selected_path` 去掉 `buffer_has(..., "Older")`。

`resume_modal_uses_caret_column_leaves`：不要再断言组头 `⌄`。第一条选中叶子符号是 `›`，未选中是空槽，标题列对齐，无 `◆`。

`modal_list.rs` 若已有 `visible_rows` 测试，补：

```rust
    #[test]
    fn visible_rows_ex_can_omit_headers() {
        let groups = [ModalGroup {
            id: "sessions",
            label: "Today",
            items: vec![ModalLeaf {
                id: "/tmp/a.jsonl",
                search_text: "alpha",
            }],
        }];
        let state = ModalListState::new();
        let rows = visible_rows_ex(&groups, &state, false);
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0], VisibleRow::Leaf { .. }));
    }
```

- [ ] **Step 2: 跑测试，确认 RED**

Run: `cargo test -p nanobuild --lib --offline resume_picker_is_flat_mtime_list_without_age_headers visible_rows_ex_can_omit_headers resume_modal_uses_caret_column_leaves -- --nocapture`

Expected: FAIL，仍画出 `Today (` 或 `visible_rows_ex` 未定义。

- [ ] **Step 3: 最小实现**

`visible_rows` 抽 `headers` 开关。Resume 的 `prepare_resume_modal` 不再分桶：所有 entry 进一组 `"sessions"`。`render_resume_modal` / `handle_session_picker_key` / `resume_selected_path` / 刷新路径一律 `visible_rows_ex(..., false)`。

删除 `resume_group_from_id`、`RESUME_GROUP_ORDER`、对 `resume_age_group` 的调用。若 `ResumeAgeGroup` 再无引用，连定义和测试一起删。

本任务**不要**实现展开，也不要改底栏文案（仍可暂时写 `←/→ fold`，T5 再改成 `expand`）。

- [ ] **Step 4: 跑测试，确认 GREEN**

Run: `cargo test -p nanobuild --lib --offline resume_picker_is_flat resume_picker_overlays resume_modal_uses_caret visible_rows_ex_can_omit -- --nocapture`

Expected: PASS。再跑全库，修仍找 `Today (` 组头的 Resume 测试。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/modal_list.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/extensions_ui.rs
git commit -m "feat(tui): flatten the resume modal and drop age-group headers"
```

---

### Task 4: Resume 元数据 + Conversation 尾扫（无 TUI）

**Files:**
- Modify: `crates/chat/src/session_preview.rs`
- Modify: `crates/chat/src/lib.rs`（导出）
- Modify: `crates/nanobuild/src/session_ui.rs`（`SessionPickerEntry` 字段；`resume_picker_entries` 填充）
- Modify: `crates/nanobuild/src/extensions_ui.rs`（`format_relative_time_long`、`format_session_timestamp`、`format_resume_session_value`）
- Modify: `crates/nanobuild/src/tui/app.rs` 测试里的 `picker_entry` 补默认字段（`resume_entries()` 走它）
- Modify: `crates/nanobuild/src/session_ui.rs` 约 3502 行另一处 `SessionPickerEntry { ... }` 字面量，同样补 `id` / `created_at` / `git_branch`
- Test: `crates/chat/src/session_preview.rs`、`crates/nanobuild/src/extensions_ui.rs`、`crates/nanobuild/src/session_ui_tests.rs`

**Interfaces:**
- Consumes: 现有 `session_picker_title`、`scan_conversation_items`、`ConversationItem::is_environment_context`
- Produces:
```rust
pub const TRANSCRIPT_PREVIEW_MAX_MESSAGES: usize = 6;
pub const TRANSCRIPT_PREVIEW_SCAN_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptSpeaker { User, Assistant }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptPreviewLine {
    pub speaker: TranscriptSpeaker,
    pub text: String,
}

pub fn session_file_id(path: &Path) -> Option<String>; // jsonl stem
pub fn session_picker_meta(path: &Path) -> Option<SessionPickerMeta>;

pub struct SessionPickerMeta {
    pub title: String,
    pub created_at: Option<SystemTime>,
    pub git_branch: Option<String>,
}

pub fn transcript_preview_from_tail(path: &Path) -> std::io::Result<Vec<TranscriptPreviewLine>>;

pub fn format_relative_time_long(ts: SystemTime, now: SystemTime) -> String;
pub fn format_session_timestamp(ts: SystemTime) -> String; // UTC `YYYY-MM-DD HH:MM:SS`
pub fn format_resume_session_value(title: &str, id: Option<&str>) -> String;
```

`SessionPickerEntry` 增加：

```rust
pub id: Option<String>,
pub created_at: Option<SystemTime>,
pub git_branch: Option<String>,
```

- [ ] **Step 1: 改失败单测**

`session_preview.rs` tests（沿用现有 `write_preview_jsonl` / `item_line`）：

```rust
    fn env_user(branch: &str) -> ConversationItem {
        ConversationItem::user(format!(
            "{}\n<cwd>/repo</cwd>\n<git_branch>{branch}</git_branch>\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ))
    }

    fn user_with_created(content: &str, created_at: &str) -> ConversationItem {
        ConversationItem::User(protocol::UserItem {
            content: content.into(),
            images: Vec::new(),
            prompt_index: Some(1),
            skill_invocation: None,
            created_at: Some(created_at.into()),
        })
    }

    #[test]
    fn session_picker_meta_reads_branch_and_created_at() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("01a03252-4641-7d62-bcf4-efa2700ba4b3.jsonl");
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(env_user("main")),
                item_line(user_with_created("first prompt", "2026-05-02T14:31:08Z")),
                item_line(ConversationItem::assistant("ack", Vec::new())),
            ],
        );
        let meta = session_picker_meta(&path).expect("meta");
        assert_eq!(meta.title, "first prompt");
        assert_eq!(meta.git_branch.as_deref(), Some("main"));
        let created = meta.created_at.expect("created_at");
        let stamp = chrono::DateTime::<chrono::Utc>::from(created)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert_eq!(stamp, "2026-05-02 14:31:08");
        assert_eq!(
            session_file_id(&path).as_deref(),
            Some("01a03252-4641-7d62-bcf4-efa2700ba4b3")
        );
    }

    #[test]
    fn transcript_preview_from_tail_returns_last_six_messages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut lines = vec![
            br#"{"schema_version":2}"#.to_vec(),
            item_line(ConversationItem::system("sys")),
            item_line(env_user("main")),
            item_line(user_with_created("first prompt", "2026-05-02T14:31:08Z")),
        ];
        for i in 0..8 {
            if i % 2 == 0 {
                lines.push(item_line(ConversationItem::assistant(
                    format!("assistant-{i}"),
                    Vec::new(),
                )));
            } else {
                lines.push(item_line(ConversationItem::user(format!("user-{i}"))));
            }
        }
        write_preview_jsonl(&path, lines);
        let preview = transcript_preview_from_tail(&path).expect("preview");
        assert_eq!(preview.len(), 6, "{preview:?}");
        assert!(
            preview
                .iter()
                .all(|line| !line.text.contains("environment_context")
                    && line.text != "first prompt"),
            "{preview:?}"
        );
        assert_eq!(preview[5].text, "user-7");
        assert_eq!(preview[5].speaker, TranscriptSpeaker::User);
        assert_eq!(preview[0].text, "assistant-2");
        assert_eq!(preview[0].speaker, TranscriptSpeaker::Assistant);
    }

    #[test]
    fn transcript_preview_from_tail_blank_user_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.jsonl");
        write_preview_jsonl(
            &path,
            [
                br#"{"schema_version":2}"#.to_vec(),
                item_line(ConversationItem::system("sys")),
                item_line(ConversationItem::user("   ")),
            ],
        );
        assert_eq!(transcript_preview_from_tail(&path).unwrap(), Vec::new());
    }
```

`first prompt` 是否落在 6 条之外：env 跳过；first user + 8 条 = 9 条合格消息，最新 6 条是 `assistant-2 … user-7`，不含 `first prompt`。若实现误把 env 算进去，`environment_context` 断言会红。

`extensions_ui.rs`：

```rust
    #[test]
    fn format_relative_time_long_matches_codex_buckets() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(format_relative_time_long(now, now), "now");
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(17 * 60), now),
            "17 minutes ago"
        );
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(2 * 3600), now),
            "2 hours ago"
        );
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(21 * 86400), now),
            "21 days ago"
        );
        assert_eq!(
            format_relative_time_long(now + Duration::from_secs(30), now),
            "now"
        ); // 时钟回拨
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(1), now),
            "1 second ago"
        );
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(17), now),
            "17 seconds ago"
        );
        assert_eq!(
            format_relative_time_long(now - Duration::from_secs(60), now),
            "1 minute ago"
        );
    }

    #[test]
    fn format_resume_session_value_joins_title_and_id() {
        assert_eq!(
            format_resume_session_value("weekly", Some("abc")),
            "weekly (abc)"
        );
        assert_eq!(format_resume_session_value("weekly", None), "weekly");
        assert_eq!(format_resume_session_value("", Some("abc")), "abc");
        assert_eq!(format_resume_session_value("", None), "-");
    }
```

`resume_picker_entries_exclude_current_and_use_first_user_prompt`：断言 `entries[0].id` 等于 previous 的 file stem。

- [ ] **Step 2: 跑测试，确认 RED**

Run: `cargo test -p chat --lib --offline session_picker_meta_reads_branch_and_created_at transcript_preview_from_tail_returns_last_six_messages transcript_preview_from_tail_blank_user_is_empty -- --nocapture`

Expected: FAIL，符号未定义。

Run: `cargo test -p nanobuild --lib --offline format_relative_time_long_matches_codex_buckets format_resume_session_value_joins_title_and_id -- --nocapture`

Expected: FAIL。

- [ ] **Step 3: 最小实现**

`session_picker_meta`：在现有 title 那趟 `scan_conversation_items` 里同时取第一条非 env User 的 `created_at`（`chrono::DateTime::parse_from_rfc3339` → `SystemTime`）和第一条 env User 的 `<git_branch>...</git_branch>`。没有 `created_at` 字符串则 `std::fs::metadata(path).and_then(|m| m.created()).ok()`；再失败 `None`。无 User 回合时返回 `None`（与今日 `session_picker_title` 相同）。

`resume_picker_entries` **只调** `session_picker_meta`（用 `meta.title`），不要再扫一遍 `session_picker_title`。`id` 用 `session_file_id`。

`transcript_preview_from_tail`：

1. `metadata.len()`；`start = len.saturating_sub(TRANSCRIPT_PREVIEW_SCAN_BYTES)`。
2. `File::open` + `seek(start)`；若 `start > 0` 丢掉第一段不完整行。
3. 解析 jsonl 为 `ConversationItem`。
4. 逆序收集 User（非 env、`content` trim 非空）和 Assistant（`content` trim 非空），最多 6 条。
5. `reverse` 后返回。IO 错误用 `Err`。

`format_relative_time_long` 对齐 Codex：`duration_since` 失败或 0 秒 → `"now"`；`< 60` 秒 → `1 second ago` / `N seconds ago`；然后 minute / hour / day（1 用单数）。`format_session_timestamp`：`DateTime::<Utc>::from(ts).format("%Y-%m-%d %H:%M:%S")`。

`resume_picker_entries` 填 `id: session_file_id(&path)` 与 meta 字段。`picker_entry` 测试辅助把新字段设为 `None`。

- [ ] **Step 4: 跑测试，确认 GREEN**

Run: `cargo test -p chat --lib --offline session_picker_meta_reads_branch_and_created_at transcript_preview_from_tail_returns_last_six_messages transcript_preview_from_tail_blank_user_is_empty -- --nocapture`

Run: `cargo test -p nanobuild --lib --offline format_relative_time_long format_resume_session_value resume_picker_entries_exclude_current -- --nocapture`

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/chat/src/session_preview.rs crates/chat/src/lib.rs crates/nanobuild/src/session_ui.rs crates/nanobuild/src/session_ui_tests.rs crates/nanobuild/src/extensions_ui.rs crates/nanobuild/src/tui/app.rs
git commit -m "feat(chat): load resume picker metadata and transcript tail previews"
```

---

### Task 5: Resume `←`/`→` 展开 Codex 详情块

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（`SessionPickerState.expanded` / `transcript_cache`；`handle_session_picker_key` 叶子 `Left`/`Right`；`render_resume_modal` 按绘制高度画详情和 hits；底栏 `←/→ expand`；`set_session_picker` 重置逻辑）
- Modify: `crates/nanobuild/src/tui/modal_window.rs`（可选：`resume_expanded_detail_lines(...)` -> `Vec<Line<'static>>`，避免 `app.rs` 再膨胀）
- Modify: `README.md` / `README.zh-CN.md`（`/resume`：可展开会话详情，不写时间分组）

**Interfaces:**
- Consumes: T4 的 `transcript_preview_from_tail`、`format_*`、`SessionPickerEntry.{id,created_at,git_branch}`
- Produces:
```rust
struct SessionPickerState {
    entries: Vec<SessionPickerEntry>,
    pending_delete: bool,
    grouped_at: SystemTime,
    expanded: Option<PathBuf>,
    transcript_cache: BTreeMap<PathBuf, Result<Vec<TranscriptPreviewLine>, String>>,
}

fn resume_expanded_detail_lines(
    entry: &SessionPickerEntry,
    preview: Result<&[TranscriptPreviewLine], &str>,
    width: usize,
    cwd: &Path,
    home: Option<&Path>,
    now: SystemTime,
) -> Vec<Line<'static>>;
```

展开手势（仅 `KeyCode::Left` / `Right`，**不要**把 `h`/`l` 当展开）：

- 选中叶子 + `Right`：`expanded = Some(path)`（已展开则无操作）。
- 选中叶子 + `Left`：若 `expanded == Some(path)` 则 `None`。
- 同时只一条 `expanded`。
- 详情只在 `selected && expanded == path` 时画。换选中隐藏详情但保留 `expanded`；过滤不清 `expanded`。
- Enter 仍 `ResumeSession`。
- `None → Some` 清 `expanded` 与 cache；关窗同样清。

绘制：

- 元数据 5 行 + 空 `  │` + `  │ Conversation:` + 预览绘制行。
- 前缀 4 列 `  │ `，最后一条绘制行 `  └ `。
- 标签宽 10，值 `FG`，标签/树线 `DIM`。
- 详情行 **无** `SELECT_BG`。选中标题：展开时符号 `⌄`（`Leaf { collapsed: Some(false) }`），未展开仍 `›`（`collapsed: None` + selected）。
- User 斜体 `FG`，Assistant `DIM`，按 `width - 4` 换行。
- 空预览：`Conversation:` 头 + `└ No transcript preview available` 斜体 DIM。
- `Err`：└ `Could not load transcript preview`。
- 缺时间/目录：值 `-`。无分支：`no branch`。Directory：`shorten_cwd`。
- 首次展开同步读盘并写入 cache。

滚动/命中：

- `y` 累加绘制高度；标题 `height=1` 进 hits；每条详情行 hits 的 index 仍是该叶子下标（点详情只选中，不 resume、不切换展开）。
- 滚动条 thumb 的 total 用绘制行数（可见叶子数 + 当前画出的详情行数）。
- `ensure_visible` 仍按可见叶子下标，保证标题在 `list_area` 内。
- 详情 hits 的 `group_id` 必须是 `None`（`handle_modal_click` 在 `Some` 时会 `toggle_fold`）。
- `set_session_picker(Some)` 在已有 picker 时（`Some → Some`）：若 `expanded` 的 path 仍在新列表里则保留，并保留该 path 的 transcript cache；path 没了则 `expanded = None`。`None → Some` / 关窗仍清掉。

- [ ] **Step 1: 改失败单测**

```rust
    #[test]
    fn resume_arrow_right_expands_codex_details_and_left_collapses() {
        let mut entry = picker_entry(
            "/tmp/01a03252-4641-7d62-bcf4-efa2700ba4b3.jsonl",
            "weekly report",
            "2h ago",
        );
        entry.id = Some("01a03252-4641-7d62-bcf4-efa2700ba4b3".into());
        entry.created_at = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_746_192_668));
        entry.modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_746_193_699);
        entry.git_branch = Some("main".into());
        let mut v = TuiView::headless_for_test(100, 32);
        v.set_session_picker(Some(&[entry]));
        let _ = v.draw();
        assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Created:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Updated:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Directory:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Branch:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Conversation:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "weekly report (01a03252-4641-7d62-bcf4-efa2700ba4b3)"), "{}", v.test_backend());
        assert!(popup_has(&v, "⌄"), "{}", v.test_backend());
        let session_y = find_row(&v, "Session:").expect("details");
        let title_y = find_row(&v, "weekly report").expect("title");
        assert!(session_y > title_y);
        // 详情无 SELECT_BG：Session 行 bg 不是 SELECT_BG
        let buf = v.test_backend().buffer();
        let x = popup_col_of(&v, session_y, "Session:");
        assert_ne!(buf[(x, session_y)].bg, rgb(SELECT_BG));
        assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
        let _ = v.draw();
        assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ResumeSession(_))
        ));
    }

    #[test]
    fn resume_click_maps_through_expanded_detail_height() {
        let first = picker_entry("/tmp/first.jsonl", "First conversation", "1h ago");
        let second = picker_entry("/tmp/second.jsonl", "Second conversation", "2h ago");
        let mut v = TuiView::headless_for_test(100, 36);
        v.set_session_picker(Some(&[first, second]));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        let first_y = find_row(&v, "First conversation").expect("first");
        let y = find_row(&v, "Second conversation").expect("second title below details");
        assert!(
            y > first_y + 1,
            "details must occupy rows between titles\n{}",
            v.test_backend()
        );
        let x = popup_col_of(&v, y, "Second conversation");
        assert!(v.handle_crossterm(mouse_down(x, y)).is_none());
        assert_eq!(v.modal_list.selected, 1);
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "Session:"),
            "details follow the selected row\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_detail_hits_use_leaf_index_without_group_id() {
        let entry = picker_entry("/tmp/only.jsonl", "Only conversation", "1h ago");
        let mut v = TuiView::headless_for_test(100, 32);
        v.set_session_picker(Some(&[entry]));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        let y = find_row(&v, "Session:").expect("detail");
        let hit = v
            .modal_row_hits
            .iter()
            .find(|(_, rect, _)| rect.y == y)
            .expect("detail hit");
        assert_eq!(hit.0, 0, "{:?}", v.modal_row_hits);
        assert!(hit.2.is_none(), "detail click must not toggle_fold: {hit:?}");
    }

    #[test]
    fn resume_filter_does_not_clear_expanded() {
        let entry = picker_entry("/tmp/alpha.jsonl", "alpha session", "1h ago");
        let mut v = TuiView::headless_for_test(100, 32);
        v.set_session_picker(Some(&[entry]));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        for ch in "zzz".chars() {
            assert!(v.handle_crossterm(key(ch)).is_none());
        }
        let _ = v.draw();
        assert!(buffer_has(&v, "No matches"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        let _ = v.draw();
        assert!(v.session_picker.is_some());
        assert!(
            buffer_has(&v, "Session:"),
            "clearing the filter must keep expanded\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_refresh_keeps_expanded_if_path_remains() {
        let a = picker_entry("/tmp/a.jsonl", "keep me", "1h ago");
        let b = picker_entry("/tmp/b.jsonl", "other", "2h ago");
        let mut v = TuiView::headless_for_test(100, 32);
        v.set_session_picker(Some(&[a.clone(), b.clone()]));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        v.set_session_picker(Some(&[a.clone(), b.clone()]));
        let _ = v.draw();
        assert!(
            buffer_has(&v, "Session:"),
            "Some→Some must keep expanded\n{}",
            v.test_backend()
        );
        v.set_session_picker(Some(&[b]));
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "Session:"),
            "dropping the expanded path clears it\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_expanded_missing_preview_keeps_conversation_header() {
        let entry = picker_entry("/tmp/missing-preview.jsonl", "empty-ish", "just now");
        let mut v = TuiView::headless_for_test(80, 28);
        v.set_session_picker(Some(&[entry]));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Conversation:"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, "No transcript preview available")
                || buffer_has(&v, "Could not load transcript preview"),
            "{}",
            v.test_backend()
        );
    }
```

底栏：断言 `←/→ expand`（或 `expand`），不再 `←/→ fold`。

- [ ] **Step 2: 跑测试，确认 RED**

Run: `cargo test -p nanobuild --lib --offline resume_arrow_right_expands_codex_details_and_left_collapses resume_click_maps_through_expanded_detail_height resume_detail_hits_use_leaf_index_without_group_id resume_filter_does_not_clear_expanded resume_refresh_keeps_expanded_if_path_remains resume_expanded_missing_preview_keeps_conversation_header -- --nocapture`

Expected: FAIL，`Right` 无操作，缓冲无 `Session:`；或两条标题仍相邻（`y == first_y + 1`）。  
不要用「点一下不展开 + 按 e」当 RED：那是今日已有行为，会假绿。

- [ ] **Step 3: 最小实现**

`SessionPickerState` 加字段。`SessionPickerState::new` / `None → Some` / 关窗：`expanded = None`，cache 清空。

`set_session_picker(Some)` 在已有 picker 时：复制旧 `expanded`，若 path 仍在 `entries` 里则留下，否则 `None`；cache 只保留还在的 path。

`handle_session_picker_key`：在非 pending、选中叶子、`KeyCode::Right` 设 `expanded = Some(path)`（已是这条则无操作）；`KeyCode::Left` 若当前就是 expanded 则清掉。`Char('h'|'l')` 仍进查询。

`render_resume_modal`：`y` 从 `list_area.y` 累加。每条叶子先画 1 行标题并 `hits.push((index, title_rect, None))`。若该行 `selected && expanded == path`，再画详情，每行 `hits.push((index, detail_rect, None))`，`y += 1`，裁切在 `list_area.bottom()`。展开标题用 `Leaf { collapsed: Some(false) }`。cache miss 则 `transcript_preview_from_tail`。

Directory 用 `self.cwd` 和 `dirs::home_dir()`（与 `self.cwd_disp` 同源）。底栏 `←/→ fold` 改成 `←/→ expand`。

README `/resume` 句：去掉时间分组暗示，写可 `←`/`→` 展开详情。

- [ ] **Step 4: 跑测试，确认 GREEN**

Run: `cargo test -p nanobuild --lib --offline resume_arrow_right_expands resume_click_maps_through resume_detail_hits_use_leaf resume_filter_does_not_clear resume_refresh_keeps_expanded resume_expanded_missing resume_picker_is_flat resume_picker_overlays -- --nocapture`

Expected: PASS。回归：打开 Resume 后 `key('e')` 仍只把 `query` 变成 `"e"`，不出现 `Session:`。

Run: `cargo test -p nanobuild --lib --offline` 与 `cargo test -p chat --lib --offline`

Expected: 全绿。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/modal_window.rs README.md README.zh-CN.md
git commit -m "feat(tui): expand resume sessions with Codex-style details"
```

---

## Self-Review

**Spec coverage:**

| Spec | Task |
| --- | --- |
| W3 `Type to search` + `─` | T1 |
| 四窗 list_view_rows 含分割线 | T1 |
| W20 `[disabled]` / 无 `enabled` / FollowTitle / 诊断同样 / SELECT_BG 通栏 | T2 |
| 回退表仍 `user/model` | T2 不改 `skill_badge` |
| W6 无年龄组 | T3 |
| 元数据字段、6 条消息、1 MiB、created()、时钟回拨 | T4 |
| W19 展开/折叠、Enter resume、点行不展开、详情无 SELECT_BG、绘制高度命中、详情 hits 无 group_id、过滤不清 expanded、Some→Some 保留 / 删 path 则清、底栏 expand | T5 |
| README | T2 + T5 |

**Placeholder scan:** 无 TBD。T4 Conversation 测试有完整 jsonl。T5 不用「点一下 + e」当 RED。Directory 用 `TuiView.cwd`。

**Type consistency:** `TranscriptPreviewLine` / `SessionPickerMeta` / `visible_rows_ex` / `modal_search_stack` / `skill_modal_badge` 前后任务同名。
