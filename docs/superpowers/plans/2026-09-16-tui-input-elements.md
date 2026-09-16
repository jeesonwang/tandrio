# TUI 输入框 FileRef 原子 element Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** 只有 Tab/Enter 选中的 `@path` 是芯片（上色、整段删、光标整颗跳过）；打字中的 `@对吧` 是普通文字。

**Architecture:** `text_element.rs` 提供通用 `InputElement`。`InputBox` 持有 `Vec<InputElement>`，`complete_mention` 登记 `FileRef`。`layout_input` 只给这些区间走 `mention_chip_parts`。不引入 textarea crate，不存 display `Line`。

**Tech Stack:** 现有 ratatui / `InputBox`。颜色：`DIM` `#6A6A6A`、`TOOL_PATH` `#A7D7A0`、`TOOL_NUMBER` `#7DD3FC`。

**Spec:** [2026-09-16-tui-input-elements-design.md](../specs/2026-09-16-tui-input-elements-design.md)

## Global Constraints

- buffer / JSONL / 提交附件仍是字面 `@path`。不 `pub` `parse_range_suffix`。不合并 shell mentions。
- 不换 `InputBox`、不移植行选择器、选中后不自动空格、历史 ↑ 不恢复 element。
- 折行仍 grapheme 切；不整颗芯片换行。
- `Style::fg(rgb(...))`；不设 `bg`；不加 `Modifier::DIM`。`DIM` 是 RGB。
- 不上色 `foo@bar`。输入框聚焦描边仍 `INPUT_FOCUS`。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。测试：`cargo test -p nanobuild --lib --offline <filter>`。
- 每个任务单独提交；不要 `git add .`（工作区有无关 TUI WIP）。
- crate 名是 `nanobuild`。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/text_element.rs` | `InputElementKind`、`InputElement`、平移 / 吸附 / 删除并集 |
| `crates/nanobuild/src/tui/input_box.rs` | 持有 `elements`；complete / 增长 / 原子删 / 光标跳过 / undo |
| `crates/nanobuild/src/tui/mod.rs` | `mod text_element` |
| `crates/nanobuild/src/tui/app.rs` | `layout_input` 只画 FileRef 区间 |

`mention_chip_parts` **不要改**。`mention_chip_ranges` 绘制不再调用。

执行顺序：**T1 → T2 → T3 → T4 → T5**。

---

### Task 1: `text_element` 几何

**Files:**
- Create: `crates/nanobuild/src/tui/text_element.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`（`mod activity;` 附近加 `mod text_element;`）

**Interfaces:**
- Consumes: 无
- Produces:

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputElementKind {
    FileRef,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InputElement {
    pub kind: InputElementKind,
    pub start: usize,
    pub end: usize,
}

pub(crate) fn element_on_cursor(elements: &[InputElement], cursor: usize) -> Option<InputElement>
pub(crate) fn snap_cursor_left(elements: &[InputElement], cursor: usize) -> usize
pub(crate) fn snap_cursor_right(elements: &[InputElement], cursor: usize) -> usize
pub(crate) fn shift_elements_insert(elements: &mut [InputElement], at: usize, len: usize)
pub(crate) fn shift_elements_delete(elements: &mut Vec<InputElement>, start: usize, end: usize)
pub(crate) fn expand_range_to_elements(elements: &[InputElement], start: usize, end: usize) -> (usize, usize)
```

- [ ] **Step 1: 写失败单测**

`text_element.rs` 先只放测试里用到的类型占位会导致编译失败；本任务测试和实现同一文件，先写 `#[cfg(test)]` 测，再补函数。把下面测试放进 `text_element.rs` 的 `#[cfg(test)] mod tests`。

```rust
use super::*;

fn file_ref(start: usize, end: usize) -> InputElement {
    InputElement {
        kind: InputElementKind::FileRef,
        start,
        end,
    }
}

#[test]
fn snap_and_on_cursor_use_inclusive_end() {
    let e = [file_ref(4, 16)];
    assert_eq!(element_on_cursor(&e, 4).map(|x| x.start), Some(4));
    assert_eq!(element_on_cursor(&e, 16).map(|x| x.start), Some(4));
    assert_eq!(element_on_cursor(&e, 3), None);
    assert_eq!(element_on_cursor(&e, 17), None);
    assert_eq!(snap_cursor_left(&e, 16), 4);
    assert_eq!(snap_cursor_left(&e, 10), 4);
    assert_eq!(snap_cursor_left(&e, 4), 4);
    assert_eq!(snap_cursor_right(&e, 4), 16);
    assert_eq!(snap_cursor_right(&e, 10), 16);
    assert_eq!(snap_cursor_right(&e, 16), 16);
}

#[test]
fn shift_insert_before_moves_element_insert_at_end_does_not_grow() {
    let mut els = vec![file_ref(4, 8)];
    shift_elements_insert(&mut els, 0, 2);
    assert_eq!(els[0], file_ref(6, 10));
    shift_elements_insert(&mut els, 10, 3);
    assert_eq!(els[0], file_ref(6, 10));
    shift_elements_insert(&mut els, 6, 1);
    assert_eq!(els[0], file_ref(7, 11));
}

#[test]
fn shift_insert_inside_grows_end() {
    let mut els = vec![file_ref(0, 5)];
    shift_elements_insert(&mut els, 5, 2);
    assert_eq!(els[0], file_ref(0, 5));
    shift_elements_insert(&mut els, 3, 2);
    assert_eq!(els[0], file_ref(0, 7));
}

#[test]
fn shift_delete_drops_overlap_and_shifts_later() {
    let mut els = vec![file_ref(0, 4), file_ref(8, 12)];
    shift_elements_delete(&mut els, 8, 12);
    assert_eq!(els, vec![file_ref(0, 4)]);
    els = vec![file_ref(0, 4), file_ref(8, 12)];
    shift_elements_delete(&mut els, 0, 2);
    assert_eq!(els, vec![file_ref(6, 10)]);
}

#[test]
fn expand_range_swallows_intersecting_elements() {
    let els = [file_ref(4, 10), file_ref(20, 25)];
    assert_eq!(expand_range_to_elements(&els, 6, 8), (4, 10));
    assert_eq!(expand_range_to_elements(&els, 0, 2), (0, 2));
    assert_eq!(expand_range_to_elements(&els, 9, 21), (4, 25));
}

#[test]
fn on_cursor_prefers_next_element_at_shared_boundary() {
    let e = [file_ref(0, 4), file_ref(4, 8)];
    assert_eq!(element_on_cursor(&e, 4).map(|x| (x.start, x.end)), Some((4, 8)));
}
```

- [ ] **Step 2: 跑测确认失败**

Run:

```bash
cargo test -p nanobuild --lib --offline snap_and_on_cursor_use_inclusive_end -- --nocapture
```

Expected: 编译失败（没有 `text_element` 模块或没有这些函数）。

- [ ] **Step 3: 最小实现**

`mod.rs` 在 `mod file_mentions;` 旁加 `mod text_element;`。

`text_element.rs` 实现（测试文件顶部）：

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputElementKind {
    FileRef,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InputElement {
    pub kind: InputElementKind,
    pub start: usize,
    pub end: usize,
}

pub(crate) fn element_on_cursor(
    elements: &[InputElement],
    cursor: usize,
) -> Option<InputElement> {
    elements
        .iter()
        .copied()
        .find(|e| e.start == cursor)
        .or_else(|| {
            elements
                .iter()
                .copied()
                .find(|e| cursor > e.start && cursor <= e.end)
        })
}

pub(crate) fn snap_cursor_left(elements: &[InputElement], cursor: usize) -> usize {
    elements
        .iter()
        .find(|e| cursor > e.start && cursor <= e.end)
        .map(|e| e.start)
        .unwrap_or(cursor)
}

pub(crate) fn snap_cursor_right(elements: &[InputElement], cursor: usize) -> usize {
    elements
        .iter()
        .find(|e| cursor >= e.start && cursor < e.end)
        .map(|e| e.end)
        .unwrap_or(cursor)
}

pub(crate) fn shift_elements_insert(elements: &mut [InputElement], at: usize, len: usize) {
    if len == 0 {
        return;
    }
    for e in elements {
        if e.start >= at {
            e.start += len;
            e.end += len;
        } else if e.end > at {
            e.end += len;
        }
    }
}

pub(crate) fn shift_elements_delete(
    elements: &mut Vec<InputElement>,
    start: usize,
    end: usize,
) {
    if end <= start {
        return;
    }
    let len = end - start;
    elements.retain_mut(|e| {
        if e.end <= start {
            true
        } else if e.start >= end {
            e.start -= len;
            e.end -= len;
            true
        } else {
            false
        }
    });
}

pub(crate) fn expand_range_to_elements(
    elements: &[InputElement],
    mut start: usize,
    mut end: usize,
) -> (usize, usize) {
    loop {
        let mut grew = false;
        for e in elements {
            if e.end <= start || e.start >= end {
                continue;
            }
            if e.start < start {
                start = e.start;
                grew = true;
            }
            if e.end > end {
                end = e.end;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    (start, end)
}
```

- [ ] **Step 4: 跑测确认通过**

Run:

```bash
cargo test -p nanobuild --lib --offline -- snap_and_on_cursor shift_insert shift_delete expand_range on_cursor_prefers --nocapture
```

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/nanobuild/src/tui/text_element.rs crates/nanobuild/src/tui/mod.rs
git commit -m "feat(tui): add atomic input element geometry helpers"
```

---

### Task 2: `InputBox` 持有 FileRef 并在选中时登记

**Files:**
- Modify: `crates/nanobuild/src/tui/input_box.rs`

**Interfaces:**
- Consumes: T1 的 `InputElement` / `InputElementKind::FileRef` / `shift_elements_*` / `element_on_cursor`
- Produces: `InputBox.elements: Vec<InputElement>`；`pub(crate) fn file_ref_ranges(&self) -> Vec<(usize, usize)>`；删掉 `mention_chip_completed`。`complete_mention` 登记一颗 FileRef。`after_edit` 不再清 elements。undo 快照含 elements。

- [ ] **Step 1: 写失败单测**

放在 `complete_mention_then_backspace_deletes_chip` 后面：

```rust
    #[test]
    fn complete_mention_registers_file_ref_that_survives_space() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        assert_eq!(box_.file_ref_ranges(), vec![(0, "@src/main.rs".len())]);
        box_.insert(' ');
        assert_eq!(box_.buffer(), "@src/main.rs ");
        assert_eq!(box_.file_ref_ranges(), vec![(0, "@src/main.rs".len())]);
        box_.insert_str("@b");
        box_.complete_mention("b.rs");
        assert_eq!(
            box_.file_ref_ranges(),
            vec![(0, "@src/main.rs".len()), ("@src/main.rs ".len(), box_.buffer().len())]
        );
        assert!(!box_.mention_open());
        box_.backspace();
        assert_eq!(box_.buffer(), "@src/main.rs ");
        assert_eq!(box_.file_ref_ranges(), vec![(0, "@src/main.rs".len())]);
    }

    #[test]
    fn undo_restores_file_ref_elements() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        assert!(!box_.file_ref_ranges().is_empty());
        assert!(box_.undo());
        assert!(box_.file_ref_ranges().is_empty());
        assert_eq!(box_.buffer(), "@src");
        assert!(box_.redo());
        assert_eq!(box_.file_ref_ranges(), vec![(0, "@src/main.rs".len())]);
    }
```

`file_ref_ranges` 还不存在 → 编译失败。

- [ ] **Step 2: 跑测确认失败**

Run:

```bash
cargo test -p nanobuild --lib --offline complete_mention_registers_file_ref_that_survives_space -- --nocapture
```

Expected: 编译失败 `cannot find method \`file_ref_ranges\``。

- [ ] **Step 3: 最小实现**

`use super::text_element::{element_on_cursor, shift_elements_delete, shift_elements_insert, InputElement, InputElementKind};`

`UndoEntry` 加 `elements: Vec<InputElement>`。

`InputBox`：删 `mention_chip_completed`，加 `elements: Vec<InputElement>`。`Default` 自动空 vec。

```rust
    pub(crate) fn file_ref_ranges(&self) -> Vec<(usize, usize)> {
        self.elements
            .iter()
            .filter(|e| e.kind == InputElementKind::FileRef)
            .map(|e| (e.start, e.end))
            .collect()
    }
```

`snapshot` / `restore` 拷贝 `elements`。`restore` 仍调 `after_edit`，但 `after_edit` 不得 `elements.clear()`。

```rust
    fn after_edit(&mut self) {
        #[cfg(test)]
        {
            self.edit_refreshes = self.edit_refreshes.saturating_add(1);
        }
        self.slash_dismissed = false;
        self.mention_dismissed = element_on_cursor(&self.elements, self.cursor).is_some();
        self.clamp_slash_idx();
    }
```

删 `should_keep_completed_mention_chip` 和所有 `mention_chip_completed` 赋值。

`elements.clear()` 放在这些函数里，紧挨着改 `buffer` 之后：`clear`、`set_text`、`submit`（`std::mem::take(&mut self.buffer)` 之后）、`tab_complete`、`history` 里两处 `self.buffer = ...`。

`dismiss_mention` 只设 `mention_dismissed = true`，不动 `elements`。

`complete_mention`：

```rust
    pub fn complete_mention(&mut self, path: &str) {
        let Some((start, end)) = self.mention_token() else {
            return;
        };
        let range = mention_token_range_suffix(&self.buffer[start..end]).to_string();
        let replacement = format!("@{path}{range}");
        self.pre_mutate(MutationKind::Replace);
        shift_elements_delete(&mut self.elements, start, end);
        self.buffer.replace_range(start..end, &replacement);
        shift_elements_insert(&mut self.elements, start, replacement.len());
        self.elements.push(InputElement {
            kind: InputElementKind::FileRef,
            start,
            end: start + replacement.len(),
        });
        self.elements.sort_by_key(|e| e.start);
        self.cursor = start + replacement.len();
        self.mention_idx = 0;
        self.mention_dismissed = true;
        self.undo.last_cursor = self.cursor;
    }
```

`insert` / `insert_str`：先看是否该拉长芯片（否则 T2 结束后 `appending_range_after_complete_does_not_reopen_mention` 会红到 T4）。

```rust
    fn file_ref_grows_with_insert(&self, at: usize, insert: &str) -> Option<usize> {
        let (idx, elem) = self.elements.iter().enumerate().find(|(_, e)| {
            e.kind == InputElementKind::FileRef && at == e.end
        })?;
        let mut token = self.buffer[elem.start..elem.end].to_string();
        token.push_str(insert);
        if token.chars().any(char::is_whitespace) {
            return None;
        }
        let rest = token.strip_prefix('@')?;
        mention_range_being_appended(rest).then_some(idx)
    }
```

若 `Some(idx)`：写入 buffer，`self.elements[idx].end += n`，**不要**再 `shift_elements_insert`。否则：写入后 `shift_elements_insert(&mut self.elements, at, n)`（`at` 是插入前 cursor；`at == end` 时这颗不拉长，空格和普通字走这条）。

`complete_mention` **不要** `post_mutate`（现有实现也不调）；只设 `undo.last_cursor`。`after_edit` 会在下一次 `insert` 时跑。

`backspace` / `delete`：把 `mention_chip_range_for_delete` 换成按 `elements`：

```rust
    fn element_range_for_delete(&self, forward: bool) -> Option<(usize, usize)> {
        self.elements.iter().find_map(|e| {
            let hit = if forward {
                self.cursor >= e.start && self.cursor < e.end
            } else {
                self.cursor > e.start && self.cursor <= e.end
            };
            hit.then_some((e.start, e.end))
        })
    }
```

命中后 `replace_range` + `shift_elements_delete` + cursor=`start`。删掉旧 `mention_chip_range_for_delete`。

`mention_open`：

```rust
    pub fn mention_open(&self) -> bool {
        !self.mention_dismissed
            && element_on_cursor(&self.elements, self.cursor).is_none()
            && self.mention_token().is_some()
            && !is_slash_prefix(&self.buffer)
    }
```

- [ ] **Step 4: 跑测确认通过**

Run:

```bash
cargo test -p nanobuild --lib --offline -- complete_mention_registers_file_ref undo_restores_file_ref complete_mention_then_backspace delete_on_dismissed_chip dismiss_mention_leaves mention_enter_inserts appending_range_after_complete complete_mention_keeps --nocapture
```

Expected: PASS。`appending_range_after_complete` 必须过（T2 已含 `:range` 拉长）。旧「选中后 Backspace 整颗删」仍过。

- [ ] **Step 5: 提交**

```bash
git add crates/nanobuild/src/tui/input_box.rs
git commit -m "feat(tui): register FileRef elements when completing @ mentions"
```

---

### Task 3: 光标整颗跳过

**Files:**
- Modify: `crates/nanobuild/src/tui/input_box.rs`（`move_left` / `move_right` / `move_home` / `move_end` / `move_word_*` / `move_visual_vertical`）

**Interfaces:**
- Consumes: T1 `snap_cursor_left` / `snap_cursor_right`；T2 `elements`
- Produces: 光标永不停留在 `(start, end)` 内部。`end` 按 ← 到 `start`；`start` 按 → 到 `end`。

- [ ] **Step 1: 写失败单测**

```rust
    fn assert_cursor_on_file_ref_boundary(box_: &InputBox) {
        for &(s, e) in &box_.file_ref_ranges() {
            assert!(
                box_.cursor() <= s || box_.cursor() >= e,
                "cursor {} inside {s}..{e}",
                box_.cursor()
            );
        }
    }

    #[test]
    fn cursor_skips_whole_file_ref() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        let end = box_.buffer().len();
        assert_eq!(box_.cursor(), end);
        box_.move_left();
        assert_eq!(box_.cursor(), 0);
        assert_cursor_on_file_ref_boundary(&box_);
        box_.move_right();
        assert_eq!(box_.cursor(), end);
        box_.insert(' ');
        box_.move_left();
        assert_eq!(box_.cursor(), end);
        box_.move_left();
        assert_eq!(box_.cursor(), 0);
        box_.move_end();
        assert_cursor_on_file_ref_boundary(&box_);
        box_.move_home();
        assert_cursor_on_file_ref_boundary(&box_);
    }
```

- [ ] **Step 2: 跑测确认失败**

Run:

```bash
cargo test -p nanobuild --lib --offline cursor_skips_whole_file_ref -- --nocapture
```

Expected: FAIL。现在 `move_left` 只退一 grapheme，`cursor` 变成 `end-1`，落在内部。

- [ ] **Step 3: 最小实现**

**不要**在 grapheme 步进之后再调 `snap_cursor_left/right`：那两个函数把 `end`/`start` 也当成要跳的边界。空格上 ← 会先落到 `end` 再被吸到 `start`，芯片前一个字上 → 会落到 `start` 再飞到 `end`。

```rust
    fn eject_if_strictly_inside(&mut self, to_start: bool) {
        let Some(e) = self
            .elements
            .iter()
            .find(|e| self.cursor > e.start && self.cursor < e.end)
        else {
            return;
        };
        self.cursor = if to_start { e.start } else { e.end };
    }

    pub fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let snapped = snap_cursor_left(&self.elements, self.cursor);
        if snapped != self.cursor {
            self.cursor = snapped;
            return;
        }
        let prev = self.buffer[..self.cursor]
            .graphemes(true)
            .next_back()
            .map(str::len)
            .unwrap_or(0);
        self.cursor -= prev;
        self.eject_if_strictly_inside(true);
    }

    pub fn move_right(&mut self) {
        if self.cursor >= self.buffer.len() {
            return;
        }
        let snapped = snap_cursor_right(&self.elements, self.cursor);
        if snapped != self.cursor {
            self.cursor = snapped;
            return;
        }
        let next = self.buffer[self.cursor..]
            .graphemes(true)
            .next()
            .map(str::len)
            .unwrap_or(0);
        self.cursor += next;
        self.eject_if_strictly_inside(false);
    }
```

`move_home` / `move_word_left` / `delta < 0` 的 `move_visual_vertical`：落地后 `eject_if_strictly_inside(true)`。  
`move_end` / `move_word_right` / `delta > 0` 的垂直移动：`eject_if_strictly_inside(false)`。

- [ ] **Step 4: 跑测确认通过**

Run:

```bash
cargo test -p nanobuild --lib --offline -- cursor_skips_whole_file_ref complete_mention_registers mention_enter_inserts --nocapture
```

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/nanobuild/src/tui/input_box.rs
git commit -m "feat(tui): skip FileRef chips atomically when moving the caret"
```

---

### Task 4: kill / 按词删吞整颗；芯片后普通字不拉长

**Files:**
- Modify: `crates/nanobuild/src/tui/input_box.rs`（`delete_word_*` / `kill_to_line_*`；回归 `insert` 不拉长普通字）

**Interfaces:**
- Consumes: T1 `expand_range_to_elements`、`shift_elements_delete`；T2 的 `file_ref_grows_with_insert`（已处理 `:range`）
- Produces: word/kill 与 element 相交则并进去。打 `x` 不拉长（T2 平移已保证；本任务用测试钉死）。

- [ ] **Step 1: 写失败单测**

改掉 `mention_chip_delete_clears_after_further_edits`（行为已变），并加：

```rust
    #[test]
    fn mention_chip_stays_atomic_after_trailing_space() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        box_.insert(' ');
        box_.backspace();
        box_.backspace();
        assert_eq!(box_.buffer(), "");
        assert!(box_.file_ref_ranges().is_empty());
    }

    #[test]
    fn typing_after_file_ref_without_range_is_plain_text() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        let chip = "@src/main.rs".len();
        box_.insert('x');
        assert_eq!(box_.buffer(), "@src/main.rsx");
        assert_eq!(box_.file_ref_ranges(), vec![(0, chip)]);
        box_.backspace();
        assert_eq!(box_.buffer(), "@src/main.rs");
        assert_eq!(box_.file_ref_ranges(), vec![(0, chip)]);
    }

    #[test]
    fn kill_to_line_start_swallows_file_ref() {
        let mut box_ = InputBox::default();
        box_.insert_str("see ");
        box_.insert_str("@src");
        box_.complete_mention("src/a.rs");
        box_.insert(' ');
        box_.kill_to_line_start();
        assert_eq!(box_.buffer(), "");
        assert!(box_.file_ref_ranges().is_empty());
    }
```

把旧测试 `mention_chip_delete_clears_after_further_edits` **删掉或改成** `mention_chip_stays_atomic_after_trailing_space`（不要留两个互相矛盾的期望）。`appending_range_after_complete` 已在 T2 过，不要改回去。

- [ ] **Step 2: 跑测确认失败**

Run:

```bash
cargo test -p nanobuild --lib --offline -- kill_to_line_start_swallows_file_ref typing_after_file_ref --nocapture
```

Expected: `kill_to_line_start_swallows_file_ref` FAIL（kill 只删到光标，可能留下半截路径或留下 element）。`typing_after_file_ref` 在 T2 平移正确时可能已过。

- [ ] **Step 3: 最小实现**

`delete_word_backward`：先 `word_boundary_left`，再并上相交的 element：

```rust
        let start = self.word_boundary_left(style);
        let (start, end) = expand_range_to_elements(&self.elements, start, self.cursor);
        ...
        self.buffer.replace_range(start..end, "");
        shift_elements_delete(&mut self.elements, start, end);
        self.cursor = start;
```

`delete_word_forward`：`(self.cursor, word_boundary_right)` 先 `expand_range_to_elements`，再 `replace_range` + `shift_elements_delete`。

`kill_to_line_start`：现有逻辑算出 `start` 后：

```rust
        let (start, end) = expand_range_to_elements(&self.elements, start, self.cursor);
        self.pre_mutate(MutationKind::Kill);
        self.buffer.replace_range(start..end, "");
        shift_elements_delete(&mut self.elements, start, end);
        self.cursor = start;
        self.post_mutate();
```

`kill_to_line_end`：对 `(self.cursor, end)` 做同样 expand，再删。普通 grapheme `backspace`/`delete` 已在 T2 按 element 整颗删，不必再改。

- [ ] **Step 4: 跑测确认通过**

Run:

```bash
cargo test -p nanobuild --lib --offline -- mention_chip_stays_atomic typing_after_file_ref kill_to_line_start_swallows appending_range_after_complete complete_mention_keeps complete_mention_then_backspace cursor_skips --nocapture
```

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/nanobuild/src/tui/input_box.rs
git commit -m "feat(tui): grow FileRef chips for :range and swallow them in kills"
```

---

### Task 5: 只给 FileRef 上色

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（`layout_input` 签名、两处生产调用、绘制测试）

**Interfaces:**
- Consumes: T2 `file_ref_ranges()`；现有 `mention_part_at` / `mention_chip_parts`
- Produces: `layout_input(..., file_refs: &[(usize, usize)])`。空切片不上路径色。

- [ ] **Step 1: 改失败单测**

`layout_input` 加最后一参。所有现有调用先能编译：非芯片测试传 `&[]`。

改绘制测试（`input_layout_paints_mention_tokens` 一组）：

- 无 refs 的 `@对吧`、`@src/main.rs`：**没有** `TOOL_PATH`。
- 有 refs 才上色。`see @src/a.rs x` 的 ref 是 `"see ".len() .. "see ".len()+"@src/a.rs".len()`。
- 两颗芯片测试必须传两段区间，不能只靠扫 `@token`。
- 折行测试：传 `[(0, buf.len())]`；`max_rows` 仍须够显示续行（当前 grapheme 满行会多一格 caret 时用 3）。

在 helpers 旁加：

```rust
    fn layout_with_refs(
        buf: &str,
        inner: usize,
        rows: usize,
        refs: &[(usize, usize)],
    ) -> InputLayout {
        layout_input(buf, buf.len(), inner, rows, "", refs)
    }
```

替换/新增：

```rust
    #[test]
    fn input_layout_does_not_paint_unselected_at_tokens() {
        for buf in ["@对吧", "@src/main.rs", "see @src"] {
            let layout = layout_with_refs(buf, 40, 1, &[]);
            assert!(
                layout
                    .lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .all(|span| span.style.fg != Some(rgb(TOOL_PATH))),
                "{buf} {layout:?}"
            );
            assert_no_input_focus_bg(&layout);
        }
    }
```

`input_layout_paints_mention_tokens`：

```rust
        let buf = "@src/main.rs";
        let layout = layout_with_refs(buf, 40, 1, &[(0, buf.len())]);
```

`input_layout_paints_mention_surrounded_by_plain_text`：`refs = [(4, 4+"@src/a.rs".len())]`（`see ` 长度 4）。

`input_layout_paints_two_mention_chips`：`buf = "@a.rs @b.rs"`，refs `[(0, 5), (6, 11)]`。

range / partial / wrap：整段 token 作为单一 ref。

`input_layout_does_not_paint_embedded_at` 仍 `&[]`。

生产调用目前有 **三处**（`rg 'layout_input\(' crates/nanobuild/src/tui/app.rs'`，含 permission 高度估算、layout 估算、draw）。都改成传 `&self.input.file_ref_ranges()`。漏一处仍会把未选中 `@token` 画绿。

加一条走 `InputBox` 的绘制测，避免只测假 refs、没接到 `file_ref_ranges`：

```rust
    #[test]
    fn input_layout_paints_completed_file_ref_from_input_box() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        let buf = box_.buffer().to_string();
        let refs = box_.file_ref_ranges();
        let layout = layout_input(&buf, buf.len(), 40, 1, "", &refs);
        assert_fg_only(span_containing(&layout.lines[0], "src/main.rs"), TOOL_PATH);
        box_.clear();
        box_.insert_str("@对吧");
        let buf = box_.buffer().to_string();
        let layout = layout_input(&buf, buf.len(), 40, 1, "", &box_.file_ref_ranges());
        assert!(
            layout
                .lines
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.fg != Some(rgb(TOOL_PATH))),
            "{layout:?}"
        );
    }
```

`app.rs` 测试模块若看不到 `InputBox`，用 `use super::super::input_box::InputBox`（或文件里已有的 `InputBox` 路径）。

其它 `layout_input("abcd\n你efgh", ...)` 和 grapheme 测试加 `&[]`。

- [ ] **Step 2: 跑测确认失败**

Run:

```bash
cargo test -p nanobuild --lib --offline input_layout_does_not_paint_unselected -- --nocapture
```

Expected: 编译失败（少参数）或旧绘制仍给所有 `@token` 上色导致断言失败。

- [ ] **Step 3: 改 `layout_input`**

签名加 `file_refs: &[(usize, usize)]`。把

```rust
    let chips = mention_chip_ranges(buffer);
```

换成 `let chips = file_refs;`。其余 `mention_part_at` / `mention_span_style` 不动。可删 `mention_chip_ranges` 的 import（若无其它引用）。

- [ ] **Step 4: 跑测确认通过**

Run:

```bash
cargo test -p nanobuild --lib --offline -- input_layout_paints_mention input_layout_keeps_mention input_layout_keeps_partial input_layout_does_not_paint mention_chip_parts mention_backspace_deletes_whole_chip mention_enter_inserts_at_rel_path cursor_skips complete_mention_registers typing_after_file_ref --nocapture
```

Expected: PASS。无 FileRef 的 `@对吧` 不上绿；选中路径仍 DIM/TOOL_PATH/无紫底。

- [ ] **Step 5: 提交**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): paint only completed FileRef mention chips"
```

---

## Spec coverage

| Spec | Task |
| --- | --- |
| §3 `InputElement` / FileRef | T1 |
| §5.1 `complete_mention` 登记；多颗；空格后仍在 | T2 |
| §5.5 undo 带 elements | T2 |
| §7 站在芯片上不开下拉 | T2 `mention_open` |
| §4 光标整颗跳过 | T3 |
| §5.2 `:range` 拉长；其后普通字不拉长 | T2 拉长 + T4 钉死普通字 |
| §5.3 Backspace/Delete 整颗；kill 并集 | T2 字删 + T4 kill |
| 两颗芯片删后一颗 | T2 `complete_mention_registers` |
| 站在芯片上不开下拉 | T2 `assert!(!box_.mention_open())` |
| §6 只画 FileRef；`@对吧` 不上色 | T5 |
| §1 不换 textarea、不自动空格、历史不恢复 | Global |
| 09-16 色值 / `mention_chip_parts` | T5 复用，不改拆分 |
| 09-11 §4 附件 | 不改 |
