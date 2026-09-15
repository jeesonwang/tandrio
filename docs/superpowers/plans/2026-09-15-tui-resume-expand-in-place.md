# TUI Resume 就地展开 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** Resume 展开中间某条时不再把标题钉到列表顶；上面已在窗口里的会话留下。`→`/`←` 只改 `expanded`，不改 `scroll`。

**Architecture:** 去掉 `resume_pin_selected_title` 钉顶分支。`resume_sync_scroll` / `resume_sync_current_scroll` / `render_resume_modal` 一律走叶子 `ensure_visible`（标题在窗口内即可）。不移植 Codex `rendered_height_between`。

**Tech Stack:** 现有 ratatui / crossterm；不新增 crate。

**Spec:** [2026-09-15-tui-resume-fullscreen-design.md](../specs/2026-09-15-tui-resume-fullscreen-design.md) §4 / R7；[2026-09-14-tui-modal-window-design.md](../specs/2026-09-14-tui-modal-window-design.md) W19（就地展开不钉顶）。

## Global Constraints

- **不要**在选中且展开时设 `list.scroll = selected`。对齐 Codex `toggle_selected_expansion`：只改展开态，不动 `scroll`。
- 绘制路径和键盘路径同一条规则：叶子下标 `ensure_visible`，不要每帧按展开态钉顶。
- 不要为了给详情腾高度把上面的会话滚走。不要为了露出下一条做限高。
- 换条仍按叶子 `ensure_visible`。不要移植 Codex `rendered_height_between`。
- 不改 `full()` 几何、滚动条按叶子、Conversation 6 行源文本、`←`/`→` 手势、点选、Enter、搜索、删除、详情不内滚。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。
- 测试：`cargo test -p nanobuild --lib --offline <filter>`（filter 不要有空格；多个测试名不要写在 `--` 前面）。
- 每个任务单独提交；不要 `git add .`。不要加入 `docs/superpowers/plans/2026-09-15-tui-modal-unselected-fg.md`。
- crate 名是 `nanobuild`。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/app.rs` | 去掉钉顶；Resume 滚动只 `ensure_visible`；改测试 |

执行顺序：**T1**（单任务）。

---

### Task 1: 展开不钉顶

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`
- Test: 同文件 `resume_expand_pins_selected_title_to_top`（改名并反转断言）

**Interfaces:**
- Consumes: 现有 `ensure_visible`、`resume_sync_scroll(list, n_rows, view_rows, pin_selected_title)`、`resume_pin_selected_title`、`resume_sync_current_scroll`
- Produces:
```rust
fn resume_sync_scroll(list: &mut ModalListState, n_rows: usize, view_rows: usize) {
    ensure_visible(list, n_rows, view_rows);
}

fn TuiView::resume_sync_current_scroll(&mut self, rows: &[VisibleRow], view_rows: usize) {
    resume_sync_scroll(&mut self.modal_list, rows.len(), view_rows);
}
```
- 删除 `resume_pin_selected_title`。不要留 `pin_selected_title: bool` 参数（停用分支也算失败：必须不能再 `scroll = selected`）。
- `render_resume_modal` 里 `resume_sync_scroll(list, rows.len(), view_rows)`，不要传入 pin。
- 键盘 / 滚轮 / query / Some→Some 已走 `resume_sync_current_scroll`：改签名后它们自动不再钉顶。不要改调用点集合，不要改 Skills/MCP/Help 的 `ensure_visible`。

- [ ] **Step 1: 写失败单测**

把 `resume_expand_pins_selected_title_to_top` **整函数**换成：

```rust
    #[test]
    fn resume_expand_keeps_sessions_above_selected() {
        let entries: Vec<SessionPickerEntry> = (0..5)
            .map(|i| picker_entry(&format!("/tmp/pin{i}.jsonl"), &format!("Pin{i}"), "1h ago"))
            .collect();
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_session_picker(Some(&entries));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert_eq!(v.modal_list.selected, 2);
        assert_eq!(v.modal_list.scroll, 0);
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert_eq!(
            v.modal_list.scroll, 0,
            "expand must not pin by setting scroll = selected\n{}",
            v.test_backend()
        );
        assert_eq!(v.modal_list.selected, 2);
        assert!(buffer_has(&v, "Pin2"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, "Pin0"),
            "sessions above the expanded title must stay visible\n{}",
            v.test_backend()
        );
    }
```

不要保留旧函数名。`80×24` + 5 条会话：`full()` 列表约 15 行，5 条都进窗口，`ensure_visible` 会保持 `scroll = 0`。今日钉顶会把 `scroll` 写成 2，并滚走 `Pin0`。

- [ ] **Step 2: 跑测确认失败**

Run: `cargo test -p nanobuild --lib --offline resume_expand_keeps_sessions_above_selected -- --nocapture`

Expected: FAIL。`scroll` 是 `2`（或缓冲里没有 `Pin0`）。不要在这一步改生产代码。

- [ ] **Step 3: 最小实现**

1. 删除 `fn resume_pin_selected_title(...)`。

2. 把 `resume_sync_scroll` 换成：

```rust
fn resume_sync_scroll(list: &mut ModalListState, n_rows: usize, view_rows: usize) {
    ensure_visible(list, n_rows, view_rows);
}
```

3. `resume_sync_current_scroll` 换成：

```rust
    fn resume_sync_current_scroll(&mut self, rows: &[VisibleRow], view_rows: usize) {
        resume_sync_scroll(&mut self.modal_list, rows.len(), view_rows);
    }
```

4. `render_resume_modal` 里把

```rust
    resume_sync_scroll(
        list,
        rows.len(),
        view_rows,
        resume_pin_selected_title(state, &rows, list),
    );
```

换成

```rust
    resume_sync_scroll(list, rows.len(), view_rows);
```

仓库 `crates/**/*.rs` 里不要再出现 `resume_pin_selected_title` 或 `pin_selected_title`。不要加 `rendered_height_between`。不要改 `scrollbar_thumb(list.selected, rows.len(), view_rows)`。

- [ ] **Step 4: 跑测确认通过**

Run: `cargo test -p nanobuild --lib --offline resume_expand_keeps_sessions_above_selected -- --nocapture`

Expected: PASS（`scroll == 0`，缓冲含 `Pin0` / `Pin2` / `Session:`）。

再跑：`cargo test -p nanobuild --lib --offline -- resume_`

Expected: 既有 Resume 测仍绿（空预览头、`←`/`→`、点选、滚动条按叶子、`resume_expand_shows_last_six_source_lines_not_whole_prompt`、三会话无 gutter）。没有名为 `resume_expand_pins_selected_title_to_top` 的测试。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "fix(tui): expand resume sessions in place instead of pinning"
```

---

## Spec 覆盖

| 锁 | 任务 |
| --- | --- |
| 展开不设 `scroll = selected` | T1 删钉顶分支 |
| 上面的会话留下（R7） | T1 `resume_expand_keeps_sessions_above_selected` |
| 绘制/键盘同一条叶子 `ensure_visible` | T1 `resume_sync_scroll` / `resume_sync_current_scroll` |
| 不移植 `rendered_height_between` | T1 禁止新增 |
| `full()` / 滚动条 / 6 行预览 / 键位 | 不改 |
| 改掉 `resume_expand_pins_selected_title_to_top` | T1 改名反转 |

## 自审

- 无 TBD。单任务：钉顶与测试是同一交付。
- 调用点不必逐个改：去掉 pin 参数后 `resume_sync_current_scroll` 的现有调用全部走 `ensure_visible`。
- `80×24` + 5 条能区分旧钉顶（`scroll=2`、无 `Pin0`）和新就地展开（`scroll=0`、有 `Pin0`）。
