# TUI Resume 近全屏 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** Resume 浮窗铺满终端（四周 1 格），展开时标题钉在列表顶、详情不内滚；Skills/MCP/Help 仍 `large()` 居中。

**Architecture:** `ModalSizing` 增加 `fill`；`full()` 让 `compute_modal_dims` 直接返回屏减 2。Resume 绘制和 `resume_list_view_rows()` 都走 `full()`。选中且展开时只设 `scroll = selected`，禁止再跑 `ensure_visible`。滚动条按叶子条数。

**Tech Stack:** 现有 ratatui / crossterm；不新增 crate。

**Spec:** [2026-09-15-tui-resume-fullscreen-design.md](../specs/2026-09-15-tui-resume-fullscreen-design.md)

## Global Constraints

- 不套 `ModalSizing::large()` 给 Resume。`large()` 比 `medium()` 矮。
- 不做详情内滚、`detail_scroll`、限高、到顶/底换条、底栏两套文案、`↑↓` 与 `j/k` 分流。
- 不移植 Codex Filter/Status/Sort、无边框整页、Ctrl+E、Grok Recap 字段。
- 不实现 TUI 滑块拖拽。
- 不改 Conversation 抽取（6 条消息、1 MiB 尾扫）、`←`/`→` 展开、点选、Enter resume、搜索、删除。
- 产品 Resume 路径不得再调用 `medium()`：`render_resume_modal`、`resume_list_view_rows`，以及任何算 Resume 窗高的函数。
- `full()` 宽高 = 屏减 2，不要 `.max(min_width)`，不要 `saturating_sub(4)`，不要 max 140。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。测试：`cargo test -p nanobuild --lib --offline <filter>`（filter 不要有空格）。
- 每个任务单独提交；不要 `git add .`。
- crate 名是 `nanobuild`。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/modal_window.rs` | `ModalSizing::full()`、`fill` 字段、`compute_modal_dims` 独立分支 |
| `crates/nanobuild/src/tui/app.rs` | Resume 用 `full()`；`resume_list_view_rows`；`resume_sync_scroll`；滚动条按叶子数 |
| `README.md` / `README.zh-CN.md` | `/resume` 近全屏，不写居中 |

执行顺序：**T1 → T2 → T3**。

---

### Task 1: `ModalSizing::full()` 几何

**Files:**
- Modify: `crates/nanobuild/src/tui/modal_window.rs`（`ModalSizing`、`compute_modal_dims`、tests）
- Test: 同文件 `mod tests`

**Interfaces:**
- Consumes: 现有 `ModalSizing::{large,medium}`、`compute_modal_dims(area, sizing) -> (u16, u16)`
- Produces:
  - `ModalSizing` 增加 `pub fill: bool`。`large()` / `medium()` 设 `fill: false`，其它字段不变。
  - `pub fn full() -> Self`：`width_pct: 1.0`，`max_width: u16::MAX`，`min_width: 20`，`v_margin: 1`，`h_pad: 2`，`v_pad: 1`，`footer_lines: 2`，`fill: true`
  - `compute_modal_dims`：若 `sizing.fill`，返回 `(area.width.saturating_sub(2), area.height.saturating_sub(2))`，不走 preferred / min / max / `saturating_sub(4)`。否则保持今日公式。
- `render_modal_window` 仍用返回的宽高居中；full 在 `100×40` 上得到 `(1,1,98,38)`。

- [ ] **Step 1: 写失败单测**

在 `large_is_wider_than_medium_and_centered` 后面加：

```rust
    #[test]
    fn full_fills_terminal_minus_one_cell_gutter() {
        let area = Rect::new(0, 0, 100, 40);
        let (w, h) = compute_modal_dims(area, &ModalSizing::full());
        assert_eq!((w, h), (98, 38));
        let (lw, lh) = compute_modal_dims(area, &ModalSizing::large());
        assert_eq!((lw, lh), (90, 26));
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(100, 40)).unwrap();
        term.draw(|f| {
            let cfg = ModalWindowConfig {
                title: "Resume session",
                shortcuts: &["↑/↓ nav", "Esc close"],
                sizing: ModalSizing::full(),
            };
            assert!(render_modal_window(f.buffer_mut(), f.area(), &mut state, &cfg).is_some());
        })
        .unwrap();
        let popup = state.popup_area.expect("popup");
        assert_eq!(popup, Rect::new(1, 1, 98, 38));
    }

    #[test]
    fn full_does_not_lift_width_with_medium_min_on_narrow_terminal() {
        let area = Rect::new(0, 0, 40, 24);
        let (w, h) = compute_modal_dims(area, &ModalSizing::full());
        assert_eq!((w, h), (38, 22));
        let mut state = ModalWindowState::new();
        let mut term = Terminal::new(TestBackend::new(40, 24)).unwrap();
        term.draw(|f| {
            let cfg = ModalWindowConfig {
                title: "Resume session",
                shortcuts: &["Esc close"],
                sizing: ModalSizing::full(),
            };
            assert!(render_modal_window(f.buffer_mut(), f.area(), &mut state, &cfg).is_some());
        })
        .unwrap();
        let popup = state.popup_area.expect("popup");
        assert_eq!(popup.x, 1);
        assert_eq!(popup.y, 1);
        assert_eq!(popup.width, 38);
        assert_ne!(popup.width, 40);
    }
```

- [ ] **Step 2: 跑测确认失败**

Run: `cargo test -p nanobuild --lib --offline full_fills_terminal_minus_one_cell_gutter full_does_not_lift_width_with_medium_min_on_narrow_terminal -- --nocapture`

Expected: FAIL 编译（`no function or associated item named full` / `no field fill`）。

- [ ] **Step 3: 最小实现**

`ModalSizing` 加 `pub fill: bool`。`large()` / `medium()` 加 `fill: false`。新增：

```rust
    pub fn full() -> Self {
        Self {
            width_pct: 1.0,
            max_width: u16::MAX,
            min_width: 20,
            v_margin: 1,
            h_pad: 2,
            v_pad: 1,
            footer_lines: 2,
            fill: true,
        }
    }
```

`compute_modal_dims` 开头：

```rust
    if sizing.fill {
        return (
            area.width.saturating_sub(2),
            area.height.saturating_sub(2),
        );
    }
```

其余公式不动。

- [ ] **Step 4: 跑测确认通过**

Run: `cargo test -p nanobuild --lib --offline full_fills_terminal_minus_one_cell_gutter full_does_not_lift_width_with_medium_min_on_narrow_terminal large_is_wider_than_medium_and_centered too_small_does_not_draw -- --nocapture`

Expected: PASS。`large()` 仍 90×26。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/modal_window.rs
git commit -m "feat(tui): add ModalSizing::full for near-fullscreen popups"
```

---

### Task 2: Resume 绘制和 Page 步长走 `full()`

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（`render_resume_modal` 的 `sizing`；`resume_list_view_rows`）
- Test: 同文件 `mod tests`

**Interfaces:**
- Consumes: T1 的 `ModalSizing::full()`、`compute_modal_dims`
- Produces: Resume 产品路径不再调用 `medium()`。`resume_list_view_rows` 用 `full()` 算 content 高，再减 2（搜索+分割线），与今日 `saturating_sub(2)` 相同，只换 sizing。

- [ ] **Step 1: 写失败单测**

在 `resume_picker_overlays_history_and_emits_selected_path` 附近加：

```rust
    #[test]
    fn resume_modal_is_near_fullscreen_on_100x40() {
        let mut v = TuiView::headless_for_test(100, 40);
        v.set_session_picker(Some(&resume_entries()));
        let _ = v.draw();
        let popup = v.modal_chrome.popup_area.expect("popup");
        assert_eq!(popup, Rect::new(1, 1, 98, 38), "{}", v.test_backend());
        assert!(v.handle_crossterm(mouse_down(0, 20)).is_none());
        assert!(v.session_picker.is_none(), "gutter click closes");
    }

    #[test]
    fn skills_modal_stays_large_centered_on_100x40() {
        let mut v = TuiView::headless_for_test(100, 40);
        assert!(v.set_skills_overlay(Some(SkillsOverlay {
            items: vec![overlay_item(
                overlay_skill(true, true),
                SkillModalGroup::Project
            )],
            selected: 0,
        })));
        let _ = v.draw();
        let popup = v.modal_chrome.popup_area.expect("popup");
        assert_eq!(popup.width, 90, "{}", v.test_backend());
        assert_eq!(popup.height, 26, "{}", v.test_backend());
        assert_eq!(popup.x, 5);
    }

    #[test]
    fn resume_page_down_uses_full_list_height_not_medium() {
        let entries: Vec<SessionPickerEntry> = (0..28)
            .map(|i| picker_entry(&format!("/tmp/p{i}.jsonl"), &format!("Page{i}"), "1h ago"))
            .collect();
        let mut v = TuiView::headless_for_test(100, 40);
        v.set_session_picker(Some(&entries));
        assert_eq!(v.modal_list.selected, 0);
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        assert_eq!(
            v.modal_list.selected, 27,
            "full() list height on 100x40 is > 25 (medium); one PageDown must reach the last of 28"
        );
    }
```

`overlay_item` / `overlay_skill` / `SkillsOverlay` 已在同文件测试模块里。`resume_entries` 也是。

- [ ] **Step 2: 跑测确认失败**

Run: `cargo test -p nanobuild --lib --offline resume_modal_is_near_fullscreen_on_100x40 resume_page_down_uses_full_list_height_not_medium skills_modal_stays_large_centered_on_100x40 -- --nocapture`

Expected: FAIL。今日 Resume `medium()` 在 `100×40` 上 popup 宽 60、高 32；PageDown 步长 25，`selected` 停在 25 而不是 27。

- [ ] **Step 3: 最小实现**

`render_resume_modal` 里：

```rust
        sizing: ModalSizing::full(),
```

`resume_list_view_rows` 里把 `ModalSizing::medium()` 换成 `ModalSizing::full()`。footer / `saturating_sub(2)` 逻辑不动。

不要改 Skills/MCP/Help 的 sizing。

- [ ] **Step 4: 跑测确认通过**

Run: `cargo test -p nanobuild --lib --offline resume_modal_is_near_fullscreen_on_100x40 resume_page_down_uses_full_list_height_not_medium skills_modal_stays_large_centered_on_100x40 resume_picker_overlays_history_and_emits_selected_path resume_modal_click_outside_closes_pending_delete -- --nocapture`

Expected: PASS。点 `(0,0)` 仍在 `popup_area` 外。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): size the resume modal to the full terminal"
```

---

### Task 3: 展开置顶、滚动条按叶子数、README

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（`resume_sync_scroll`、绘制、键盘、滚轮）
- Modify: `README.md`、`README.zh-CN.md`
- Test: `crates/nanobuild/src/tui/app.rs` `mod tests`

**Interfaces:**
- Consumes: T2 的 `full()` Resume；现有 `ensure_visible`、`scrollbar_thumb`、`expand_selected_resume_session`
- Produces:
  - `fn resume_pin_selected_title(state: &SessionPickerState, rows: &[VisibleRow], list: &ModalListState) -> bool`
  - `fn resume_sync_scroll(list: &mut ModalListState, n_rows: usize, view_rows: usize, pin_selected_title: bool)`
    - `pin_selected_title == true`：`list.scroll = list.selected.min(n_rows.saturating_sub(1))`（`n_rows==0` 则 0）。**不要**调用 `ensure_visible`。
    - 否则：`ensure_visible(list, n_rows, view_rows)`。
  - `render_resume_modal`：`ensure_visible` 换成 `resume_sync_scroll(..., resume_pin_selected_title(...))`。滚动条 `scrollbar_thumb(list.selected, rows.len(), view_rows)`，不要 `rows.len() + detail_lines.len()`。有 thumb 才把 `inner_w` 减 1。
  - Resume 每一处 `ensure_visible` 都换成同一条 `resume_sync_scroll`（用**当前** `self.session_picker` 和**当前**可见行，不要用 `handle_session_picker_key` 开头那份 clone）：
    - `handle_session_picker_key`：`↑↓`/`j k`/Page（`old`）；`query_changed || fold_changed` 之后（`new`）；`←`/`→` 在 `collapse_selected_resume_session` / `expand_selected_resume_session` 之后
    - `move_resume_selection`（滚轮）
    - `push_resume_query_chars`
    - `set_session_picker` 的 Some→Some 刷新
- 底栏文案不改。不要改 Skills/MCP/Help 的 `ensure_visible`。

- [ ] **Step 1: 写失败单测**

```rust
    #[test]
    fn resume_expand_pins_selected_title_to_top() {
        let entries: Vec<SessionPickerEntry> = (0..5)
            .map(|i| picker_entry(&format!("/tmp/pin{i}.jsonl"), &format!("Pin{i}"), "1h ago"))
            .collect();
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_session_picker(Some(&entries));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert_eq!(v.modal_list.selected, 2);
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert_eq!(v.modal_list.scroll, 2, "ensure_visible must not reset pin to 0");
        assert!(buffer_has(&v, "Pin2"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "Pin0"),
            "sessions above the expanded title are scrolled away\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_expand_does_not_add_scrollbar_gutter_for_three_sessions() {
        let entries = [
            picker_entry("/tmp/a.jsonl", "Alpha session title", "1h ago"),
            picker_entry("/tmp/b.jsonl", "Beta session title", "2h ago"),
            picker_entry("/tmp/c.jsonl", "Gamma session title", "3h ago"),
        ];
        // 80×16 + full() → list view_rows ≈ 7. 3 titles + ~8 empty-preview
        // detail lines ≈ 11 > 7, so painted_total would show a thumb.
        let mut v = TuiView::headless_for_test(80, 16);
        v.set_session_picker(Some(&entries));
        let _ = v.draw();
        assert!(!buffer_has(&v, "█"), "collapsed 3 rows need no thumb\n{}", v.test_backend());
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "█"),
            "details must not create a scrollbar thumb\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_scrollbar_follows_leaf_index_when_many_sessions() {
        let entries: Vec<SessionPickerEntry> = (0..40)
            .map(|i| picker_entry(&format!("/tmp/many{i}.jsonl"), &format!("Many{i}"), "1h ago"))
            .collect();
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_session_picker(Some(&entries));
        let _ = v.draw();
        assert!(buffer_has(&v, "█"), "40 leaves need a thumb\n{}", v.test_backend());
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(
            buffer_has(&v, "█"),
            "expand must keep leaf-count thumb\n{}",
            v.test_backend()
        );
    }
```

- [ ] **Step 2: 跑测确认失败**

Run: `cargo test -p nanobuild --lib --offline resume_expand_pins_selected_title_to_top resume_expand_does_not_add_scrollbar_gutter_for_three_sessions resume_scrollbar_follows_leaf_index_when_many_sessions -- --nocapture`

Expected: FAIL。今日每帧 `ensure_visible` 在 `n <= view` 时把 `scroll` 打回 0，`Pin0` 仍在；`80×16` 上 3 条 + 空预览详情的 `painted_total` > `view_rows`，展开后出现 `█`。

- [ ] **Step 3: 最小实现**

在 `render_resume_modal` 附近加：

```rust
fn resume_pin_selected_title(
    state: &SessionPickerState,
    rows: &[VisibleRow],
    list: &ModalListState,
) -> bool {
    match selected_row(rows, list) {
        Some(VisibleRow::Leaf { item_id, .. }) => state
            .expanded
            .as_ref()
            .is_some_and(|path| path.to_string_lossy() == *item_id),
        _ => false,
    }
}

fn resume_sync_scroll(
    list: &mut ModalListState,
    n_rows: usize,
    view_rows: usize,
    pin_selected_title: bool,
) {
    if pin_selected_title {
        list.scroll = if n_rows == 0 {
            0
        } else {
            list.selected.min(n_rows.saturating_sub(1))
        };
        return;
    }
    ensure_visible(list, n_rows, view_rows);
}
```

`render_resume_modal` 把 `ensure_visible(list, rows.len(), view_rows);` 换成：

```rust
    resume_sync_scroll(
        list,
        rows.len(),
        view_rows,
        resume_pin_selected_title(state, &rows, list),
    );
```

滚动条：

```rust
    let mut inner_w = list_area.width as usize;
    let mut detail_lines = resume_expanded_details(state, &rows, list, inner_w, cwd, home, now);
    let mut thumb = scrollbar_thumb(list.selected, rows.len(), view_rows);
    if thumb.is_some() {
        inner_w = list_area.width.saturating_sub(1) as usize;
        detail_lines = resume_expanded_details(state, &rows, list, inner_w, cwd, home, now);
        thumb = scrollbar_thumb(list.selected, rows.len(), view_rows);
    }
```

删掉 `painted_total`。

把 Resume 路径上每一处 `ensure_visible` 换成 `resume_sync_scroll`（先 `resume_pin_selected_title`）：

- `handle_session_picker_key`：Up/Down/Page 用 `old`；`query_changed || fold_changed` 用 `new`；`Left`/`Right` 在 collapse/expand **之后**调用（expanded 已变，必须读 `self.session_picker`，不要用函数开头那份 clone）
- `move_resume_selection`
- `push_resume_query_chars`（`new`）
- `set_session_picker` 的 Some→Some 刷新（`new_rows`）

不要改 Help/Skills/MCP 的 `ensure_visible`。

README.md 把

`/resume` lists other sessions by last `/rename` title (else first user line) and relative mtime in a centered modal (searchable; expand a session with ←/→)

改成

`/resume` lists other sessions by last `/rename` title (else first user line) and relative mtime in a near-fullscreen modal (searchable; expand a session with ←/→)

README.zh-CN.md 把

`/resume` 按最后一次 `/rename` 的标题（否则第一句用户话）和相对 mtime 用居中浮窗列出其它会话（可搜索，可用 ←/→ 展开详情）

改成

`/resume` 按最后一次 `/rename` 的标题（否则第一句用户话）和相对 mtime 用近全屏浮窗列出其它会话（可搜索，可用 ←/→ 展开详情）

不要写 Filter/Status/Sort、详情内滚、`large`/`medium` 百分比。

- [ ] **Step 4: 跑测确认通过**

Run: `cargo test -p nanobuild --lib --offline resume_expand_pins_selected_title_to_top resume_expand_does_not_add_scrollbar_gutter_for_three_sessions resume_scrollbar_follows_leaf_index_when_many_sessions resume_arrow_right_expands_codex_details_and_left_collapses resume_click_maps_through_expanded_detail_height resume_detail_hits_use_leaf_index_without_group_id resume_filter_does_not_clear_expanded resume_key_e_types_query_and_does_not_expand -- --nocapture`

Expected: PASS。

再跑：`cargo test -p nanobuild --lib --offline -- resume_`

Expected: Resume 相关全绿。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs README.md README.zh-CN.md
git commit -m "feat(tui): pin expanded resume titles and scrollbar to session rows"
```

---

## 自检

| Spec | 任务 |
| --- | --- |
| `full()` 屏减 2、`(1,1)`、`100×40` → 98×38 | T1 |
| `40×24` → 38×22，不贴边 | T1 |
| 不 `.max(min_width)` / 不 `saturating_sub(4)` | T1 |
| Resume 绘制 `full()`，Skills 仍 `large()` | T2 |
| `resume_list_view_rows` 用 `full()`，Page 步长变大 | T2 |
| 点 1 格边关窗 | T2（既有 outside 测 + 新测 `(0,20)`） |
| 选中且展开：`scroll = selected`，禁止 `ensure_visible` | T3 |
| 滚动条 / gutter 只看叶子数（3 条用 `80×16` 才能 RED） | T3 |
| Resume 所有 `ensure_visible`（含 query / 滚轮 / Some→Some）走 pin | T3 |
| 无 `detail_scroll`；`↑↓`/滚轮只换会话 | T3 + 既有测 |
| README 近全屏 | T3 |
| 字段 / `←→` / Enter / `e` 进查询 | 不改代码；T3 回归既有测 |
