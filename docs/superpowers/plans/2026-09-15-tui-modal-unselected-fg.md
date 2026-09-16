# TUI 浮窗未选中标题提亮 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** 四个浮窗未选中叶子标题和组头标题用 `FG` `#E6E6E6`，右侧栏 / 开合符仍 `DIM`，选中行不变。

**Architecture:** 只改共享绘制函数 `modal_list_row_line` 里未选中标题的 `fg`。四窗都走 `paint_modal_header` / `paint_modal_leaf`，不必改 `app.rs` 绘制。MCP 不可选工具行继续走 `dim_overlay_line`，保持 `DIM`。

**Tech Stack:** 现有 ratatui；不新增 crate、不新增主题 token。颜色：`FG` `#E6E6E6`、`DIM` `#6A6A6A`、`BRANCH` `#C4B5FD`、`SELECT_BG` `#242424`。

**Spec:** [2026-09-14-tui-modal-window-design.md](../specs/2026-09-14-tui-modal-window-design.md) §5.2、W16、W18。

## Global Constraints

- 无 Tab、无 vim、无 footer 可点、无 embedded、无 Codex 两行叶子、无选中暖黄（不用 `WRITING`）。
- 不改 `SetSkillEnabled`、写盘、斜杠解析、Skill 名规范化、MCP 连接、会话删盘语义。
- 不改 `InputEvent`。不改点窗外 / `[X]` / Esc / 搜索栏行为。
- 不新增主题常量。搜索栏、底栏、边框、空态 `No matches`、MCP 工具行仍 `DIM`。
- 选中叶子仍是 `›` + `BRANCH` + `SELECT_BG`；选中组头仍是开合符 `DIM`、标题 `FG` + bold、整行 `SELECT_BG`。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。测试：`cargo test -p nanobuild --lib --offline <filter>`。
- 每个任务单独提交；不要 `git add .`。
- crate 名是 `nanobuild`。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/modal_window.rs` | `modal_list_row_line` 未选中标题色；本任务只改这一处产品代码 |

`app.rs` 的 `paint_modal_header` / `paint_modal_leaf` 原样转发，不要动。MCP 工具行 `dim_overlay_line` 不要动。

执行顺序：**T1**（单任务）。

---

### Task 1: 未选中标题 `FG`，开合符与右侧栏仍 `DIM`

**Files:**
- Modify: `crates/nanobuild/src/tui/modal_window.rs`（`modal_list_row_line` 的 `glyph_style` / `label_style`；同文件 tests）

**Interfaces:**
- Consumes: 现有 `modal_list_row_line(label, right, width, selected, kind) -> Line`
- Produces: 同一签名。未选中 `Leaf` 标题 `FG`（无 bold）；未选中 `Header` 标题 `FG` + bold；未选中开合符 `DIM`；右侧栏一律 `DIM`。选中叶子仍 `BRANCH`。

- [ ] **Step 1: 改失败单测**

在 `unselected_plain_leaf_reserves_caret_column_without_diamond` 里把标题断言从 `DIM` 改成 `FG`，并锁住右侧栏仍是 `DIM`：

```rust
        let title_span = line
            .spans
            .iter()
            .find(|span| span.content.contains("当前代码"))
            .expect("title span");
        assert_eq!(title_span.style.fg, Some(rgb(FG)), "{title_span:?}");
        assert!(
            !title_span.style.add_modifier.contains(Modifier::BOLD),
            "{title_span:?}"
        );
        let meta = line
            .spans
            .iter()
            .find(|span| span.content.contains("36m ago"))
            .expect("meta");
        assert_eq!(meta.style.fg, Some(rgb(DIM)), "{meta:?}");
```

注意：ratatui `Style` 的加粗位是 `add_modifier`，不是 `modifier`。当前代码用 `style.add_modifier.contains(Modifier::BOLD)`（与 `search_bar_paints_reversed_cursor_when_active_and_empty` 查 `modifier` 的方式不同：`Cell` 用 `modifier`，`Style` 用 `add_modifier`）。

在 `header_uses_chevron_down_when_expanded_and_chevron_when_collapsed` 末尾补组头颜色（展开 / 折叠都测）：

```rust
        let title = expanded
            .spans
            .iter()
            .find(|span| span.content.contains("Today"))
            .expect("header title");
        let glyph = expanded
            .spans
            .iter()
            .find(|span| span.content.contains(MODAL_CHEVRON_DOWN))
            .expect("header glyph");
        assert_eq!(title.style.fg, Some(rgb(FG)), "{title:?}");
        assert!(
            title.style.add_modifier.contains(Modifier::BOLD),
            "{title:?}"
        );
        assert_eq!(glyph.style.fg, Some(rgb(DIM)), "{glyph:?}");

        let collapsed_title = collapsed
            .spans
            .iter()
            .find(|span| span.content.contains("Older"))
            .expect("collapsed title");
        assert_eq!(collapsed_title.style.fg, Some(rgb(FG)));
        assert!(collapsed_title
            .style
            .add_modifier
            .contains(Modifier::BOLD));
```

在 `expandable_leaf_uses_chevron_when_collapsed` 里给未选中 MCP 服务器补颜色（折叠那条 `line`）：

```rust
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
        let meta = line
            .spans
            .iter()
            .find(|span| span.content.contains("ready"))
            .expect("meta");
        assert_eq!(title.style.fg, Some(rgb(FG)), "{title:?}");
        assert!(
            !title.style.add_modifier.contains(Modifier::BOLD),
            "{title:?}"
        );
        assert_eq!(caret.style.fg, Some(rgb(DIM)), "{caret:?}");
        assert_eq!(meta.style.fg, Some(rgb(DIM)), "{meta:?}");
```

不要改 `selected_plain_leaf_uses_chevron_and_branch_purple` 和 `selected_expandable_leaf_keeps_fold_glyph_in_branch_purple`：它们必须继续锁 `BRANCH`。

- [ ] **Step 2: 跑测确认失败**

```bash
cargo test -p nanobuild --lib --offline -- unselected_plain_leaf_reserves_caret_column_without_diamond header_uses_chevron_down_when_expanded_and_chevron_when_collapsed expandable_leaf_uses_chevron_when_collapsed -- --nocapture
```

Expected: 至少 `unselected_plain_leaf_reserves_caret_column_without_diamond` 失败，实际 `Some(Rgb(106, 106, 106))`（`DIM`），期望 `Some(Rgb(230, 230, 230))`（`FG`）。组头 / MCP 未选中标题同样仍是 `DIM`，新断言也会红。

- [ ] **Step 3: 最小实现**

只改 `modal_list_row_line` 里这段。`right_style` 保持 `DIM`。选中叶子分支不要动。

当前：

```rust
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
        (Style::default().fg(rgb(DIM)), Style::default().fg(rgb(DIM)))
    };
```

改为：

```rust
    let (glyph_style, label_style) = if kind.is_header() {
        (
            Style::default().fg(rgb(DIM)),
            Style::default().fg(rgb(FG)).add_modifier(Modifier::BOLD),
        )
    } else if selected {
        let purple = Style::default()
            .fg(rgb(BRANCH))
            .add_modifier(Modifier::BOLD);
        (purple, purple)
    } else {
        (Style::default().fg(rgb(DIM)), Style::default().fg(rgb(FG)))
    };
```

组头选中 / 未选中标题现在都是 `FG` + bold，选中靠 `SELECT_BG` 区分（spec §5.2）。不要改 `slot()`、不要改 `dim_overlay_line`、不要改 `app.rs`。

- [ ] **Step 4: 跑测确认通过**

```bash
cargo test -p nanobuild --lib --offline -- unselected_plain_leaf_reserves_caret_column_without_diamond header_uses_chevron_down_when_expanded_and_chevron_when_collapsed expandable_leaf_uses_chevron_when_collapsed selected_plain_leaf_uses_chevron_and_branch_purple selected_expandable_leaf_keeps_fold_glyph_in_branch_purple selected_header_keeps_fold_glyph --quiet
```

Expected: 全绿。

再跑：

```bash
cargo test -p nanobuild --lib --offline --quiet
```

Expected: 全绿。`cargo build -p nanobuild --lib --offline` 无 `dead_code` / unused import。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/modal_window.rs
git commit -m "$(cat <<'EOF'
fix(tui): brighten unselected modal titles to FG

Unselected leaf and header titles use FG so Resume/Skills/MCP/Help
lists stay readable. Timestamps and fold glyphs remain DIM.
EOF
)"
```

---

## Spec 覆盖

| Spec | 任务 |
| --- | --- |
| 未选中不可折叠叶子标题 `FG`，无 bold | T1 `unselected_plain_leaf_...` |
| 未选中组头标题 `FG` + bold，开合符 `DIM` | T1 `header_uses_chevron_down_...` |
| 未选中 MCP 服务器标题 `FG`，开合符 / 右侧栏 `DIM` | T1 `expandable_leaf_uses_chevron_when_collapsed` |
| 右侧栏选中仍 `DIM` | 已有 `selected_plain_leaf_uses_chevron_and_branch_purple` |
| 选中叶子 `BRANCH` + `SELECT_BG` | 已有 selected 单测，T1 不得改 |
| MCP 工具行 `DIM` | 不改 `dim_overlay_line` |
| 搜索栏 / 底栏 / 边框 `DIM` | 不改 `render_search_bar` / chrome |
| W16 / W18 | T1 |
| 四窗 | 共享 `modal_list_row_line`，不分别改四窗 |
