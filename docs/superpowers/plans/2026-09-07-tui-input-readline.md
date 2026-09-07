# TUI Input Readline Editing Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让 nanobuild TUI 输入框支持 Grok Build 同款 readline 编辑、Ctrl-Z undo，以及 Esc-Esc 清空草稿或打开 rewind。

**Architecture:** 在现有 `InputBox` 上增加词/行编辑与快照 undo 栈；`TuiView` 把 CONTROL 拦截改成白名单，并把无修饰 Esc 交给独立双击状态机。打开 rewind 发已有的 `InputEvent::Line("/rewind")`，不新增事件变体，不引入 `xai-ratatui-textarea`。

**Tech Stack:** Rust 2021、crossterm `KeyEvent`、现有 `InputBox` / `TuiView` / `TranscriptModel`。

**Spec:** `docs/superpowers/specs/2026-09-07-tui-input-readline-design.md`

## Global Constraints

- 不引入、不 vendoring `xai-ratatui-textarea`。
- 不做 kill-ring、Ctrl-Y yank、stash、Ctrl-S 找回草稿。
- 不用 Esc 取消正在进行的 turn；取消仍是 Ctrl-C。
- 不改权限卡、斜杠命令集合、`session_ui` 的 `/rewind` 处理。
- 不新增 `InputEvent` 变体。
- 光标继续按 UTF-8 `char` 边界移动，不引入 `unicode-segmentation`。
- 不把 Ctrl-R 绑成 redo。
- 未映射的 CONTROL / ALT / SUPER / META 字符键吞掉，不得插入对应字母。
- 每个任务先写失败测试，再做最小实现；每个任务结束只提交该任务列出的文件。
- 提交前该任务相关测试必须通过。全量 `cargo fmt`、`cargo test -p nanobuild --lib tui::`、`cargo clippy -p nanobuild --all-targets -- -D warnings` 在最后任务执行。
- 不要把无关脏文件（例如未跟踪的 `CHANGELOG.md`）带进提交。

---

## File Structure

- Modify `crates/nanobuild/src/tui/input_box.rs`: `WordStyle`、词移动/删除、行内 kill、undo/redo 栈；现有 `insert`/`backspace`/`delete`/`set_text`/`clear`/`history`/`tab_complete`/`submit` 接入突变种类。
- Modify `crates/nanobuild/src/tui/app.rs`: CONTROL 白名单、浮层修饰键过滤、readline 按键映射、Esc 双击状态机。
- Modify `crates/nanobuild/src/tui/transcript.rs`: 增加 `has_user_entry()`。
- `crates/nanobuild/src/tui/mod.rs` 已 `pub use input_box::*`，`WordStyle` 公开即可，不必改 mod。

### Task 1: Word delete and word movement

**Files:**
- Modify: `crates/nanobuild/src/tui/input_box.rs`
- Test: `crates/nanobuild/src/tui/input_box.rs` (`mod tests`)

**Interfaces:**
- Consumes: 现有 `InputBox::{insert, insert_str, cursor, buffer}` 与按 `char` 边界的光标。
- Produces:
  - `pub enum WordStyle { Small, WhitespaceDelimited }`
  - `InputBox::delete_word_backward(&mut self, style: WordStyle)`
  - `InputBox::delete_word_forward(&mut self, style: WordStyle)`
  - `InputBox::move_word_left(&mut self, style: WordStyle)`
  - `InputBox::move_word_right(&mut self, style: WordStyle)`
  - 空缓冲、行首/行尾时这些方法是空操作。

- [ ] **Step 1: Write the failing tests**

在 `input_box.rs` 的 `mod tests` 末尾追加：

```rust
    #[test]
    fn ctrl_w_unix_word_rubout_deletes_to_whitespace() {
        let mut box_ = InputBox::default();
        box_.insert_str("git commit -m hello-world");
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        assert_eq!(box_.buffer(), "git commit -m ");
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        assert_eq!(box_.buffer(), "git commit ");
    }

    #[test]
    fn small_word_delete_stops_at_punctuation() {
        let mut box_ = InputBox::default();
        box_.insert_str("hello-world");
        box_.delete_word_backward(WordStyle::Small);
        assert_eq!(box_.buffer(), "hello-");
        assert_eq!(box_.cursor(), "hello-".len());
    }

    #[test]
    fn small_word_move_and_forward_delete() {
        let mut box_ = InputBox::default();
        box_.insert_str("hello-world");
        box_.move_home();
        box_.move_word_right(WordStyle::Small);
        assert_eq!(box_.cursor(), "hello".len());
        box_.delete_word_forward(WordStyle::Small);
        assert_eq!(box_.buffer(), "helloworld");
        box_.move_word_left(WordStyle::Small);
        assert_eq!(box_.cursor(), 0);
    }

    #[test]
    fn word_ops_are_noops_on_empty_and_edges() {
        let mut box_ = InputBox::default();
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        box_.delete_word_forward(WordStyle::Small);
        box_.move_word_left(WordStyle::Small);
        box_.move_word_right(WordStyle::Small);
        assert_eq!(box_.buffer(), "");
        assert_eq!(box_.cursor(), 0);
    }

    #[test]
    fn unix_word_rubout_treats_newline_as_whitespace() {
        let mut box_ = InputBox::default();
        box_.insert_str("foo\nbar");
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        assert_eq!(box_.buffer(), "foo\n");
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        assert_eq!(box_.buffer(), "");
    }
```

- [ ] **Step 2: Run tests to verify they fail**

```bash
cargo test -p nanobuild --lib tui::input_box -- --nocapture
```

Expected: FAIL，`WordStyle` / `delete_word_backward` 未定义。

- [ ] **Step 3: Write the minimal implementation**

在 `input_box.rs` 的 `HISTORY_CAP` 旁增加：

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordStyle {
    Small,
    WhitespaceDelimited,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordClass {
    Whitespace,
    Word,
    Punctuation,
}

fn word_class(ch: char, style: WordStyle) -> WordClass {
    if ch.is_whitespace() {
        WordClass::Whitespace
    } else if style == WordStyle::WhitespaceDelimited || ch.is_alphanumeric() || ch == '_' {
        WordClass::Word
    } else {
        WordClass::Punctuation
    }
}

fn prev_char(text: &str, cursor: usize) -> Option<char> {
    text[..cursor].chars().next_back()
}

fn next_char(text: &str, cursor: usize) -> Option<char> {
    text[cursor..].chars().next()
}
```

在 `impl InputBox` 中 `move_right` 之后加入（删除路径走现有 `edit_live` + `after_edit`；本任务还没有 undo 栈）：

```rust
    pub fn delete_word_backward(&mut self, style: WordStyle) {
        let start = self.word_boundary_left(style);
        if start == self.cursor {
            return;
        }
        self.edit_live();
        self.buffer.replace_range(start..self.cursor, "");
        self.cursor = start;
        self.after_edit();
    }

    pub fn delete_word_forward(&mut self, style: WordStyle) {
        let end = self.word_boundary_right(style);
        if end == self.cursor {
            return;
        }
        self.edit_live();
        self.buffer.replace_range(self.cursor..end, "");
        self.after_edit();
    }

    pub fn move_word_left(&mut self, style: WordStyle) {
        self.cursor = self.word_boundary_left(style);
    }

    pub fn move_word_right(&mut self, style: WordStyle) {
        self.cursor = self.word_boundary_right(style);
    }

    fn word_boundary_left(&self, style: WordStyle) -> usize {
        let mut index = self.cursor;
        while let Some(ch) = prev_char(&self.buffer, index) {
            if word_class(ch, style) != WordClass::Whitespace {
                break;
            }
            index -= ch.len_utf8();
        }
        let class = prev_char(&self.buffer, index).map(|ch| word_class(ch, style));
        let Some(class) = class else {
            return index;
        };
        if class == WordClass::Whitespace {
            return index;
        }
        while let Some(ch) = prev_char(&self.buffer, index) {
            if word_class(ch, style) != class {
                break;
            }
            index -= ch.len_utf8();
        }
        index
    }

    fn word_boundary_right(&self, style: WordStyle) -> usize {
        let mut index = self.cursor;
        while let Some(ch) = next_char(&self.buffer, index) {
            if word_class(ch, style) != WordClass::Whitespace {
                break;
            }
            index += ch.len_utf8();
        }
        let class = next_char(&self.buffer, index).map(|ch| word_class(ch, style));
        let Some(class) = class else {
            return index;
        };
        if class == WordClass::Whitespace {
            return index;
        }
        while let Some(ch) = next_char(&self.buffer, index) {
            if word_class(ch, style) != class {
                break;
            }
            index += ch.len_utf8();
        }
        index
    }
```

- [ ] **Step 4: Run tests to verify they pass**

```bash
cargo test -p nanobuild --lib tui::input_box -- --nocapture
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/input_box.rs
git commit -m "$(cat <<'EOF'
feat(tui): add readline word movement and deletion

Give InputBox unix-word rubout and punctuation-aware word bounds so
Ctrl-W and Alt-B/F can share one char-class scanner.
EOF
)"
```

### Task 2: Kill to logical line start and end

**Files:**
- Modify: `crates/nanobuild/src/tui/input_box.rs`
- Test: `crates/nanobuild/src/tui/input_box.rs`

**Interfaces:**
- Consumes: Task 1 的 `InputBox`；现有 `move_home` / `move_end` 的逻辑行定义（`\n` 分割）。
- Produces:
  - `InputBox::kill_to_line_start(&mut self)`
  - `InputBox::kill_to_line_end(&mut self)`
  - 光标已在行首且不是缓冲开头时，Ctrl-U 删除前一个 `\n`。
  - 光标已在行尾且后面还有 `\n` 时，Ctrl-K 删除该 `\n`。

- [ ] **Step 1: Write the failing tests**

```rust
    #[test]
    fn kill_to_line_start_and_end_stay_on_logical_line() {
        let mut box_ = InputBox::default();
        box_.insert_str("aaa\nbbb\nccc");
        box_.move_home();
        box_.move_right();
        box_.move_right();
        assert_eq!(&box_.buffer()[..box_.cursor()], "aaa\nbb");
        box_.kill_to_line_start();
        assert_eq!(box_.buffer(), "aaa\n\nccc");
        assert_eq!(box_.cursor(), "aaa\n".len());
        box_.kill_to_line_end();
        assert_eq!(box_.buffer(), "aaa\nccc");
        assert_eq!(box_.cursor(), "aaa\n".len());
    }

    #[test]
    fn kill_at_line_boundary_removes_newline() {
        let mut box_ = InputBox::default();
        box_.insert_str("aaa\nbbb");
        box_.move_home();
        box_.kill_to_line_start();
        assert_eq!(box_.buffer(), "aaabbb");
        assert_eq!(box_.cursor(), 3);

        let mut box_ = InputBox::default();
        box_.insert_str("aaa\nbbb");
        box_.move_home();
        box_.move_left();
        box_.kill_to_line_end();
        assert_eq!(box_.buffer(), "aaabbb");
        assert_eq!(box_.cursor(), 3);
    }

    #[test]
    fn kill_on_empty_buffer_is_noop() {
        let mut box_ = InputBox::default();
        box_.kill_to_line_start();
        box_.kill_to_line_end();
        assert_eq!(box_.buffer(), "");
    }
```

- [ ] **Step 2: Run tests to verify they fail**

```bash
cargo test -p nanobuild --lib tui::input_box::tests::kill -- --nocapture
```

Expected: FAIL，`kill_to_line_start` 未定义。

- [ ] **Step 3: Write the minimal implementation**

```rust
    pub fn kill_to_line_start(&mut self) {
        let line_start = self.buffer[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        let start = if self.cursor > line_start {
            line_start
        } else if self.cursor > 0 {
            self.cursor - 1
        } else {
            return;
        };
        self.edit_live();
        self.buffer.replace_range(start..self.cursor, "");
        self.cursor = start;
        self.after_edit();
    }

    pub fn kill_to_line_end(&mut self) {
        let line_end = self.buffer[self.cursor..]
            .find('\n')
            .map_or(self.buffer.len(), |index| self.cursor + index);
        let end = if self.cursor < line_end {
            line_end
        } else if self.cursor < self.buffer.len() {
            self.cursor + 1
        } else {
            return;
        };
        self.edit_live();
        self.buffer.replace_range(self.cursor..end, "");
        self.after_edit();
    }
```

把这两个方法放在 Task 1 的词方法旁边。

- [ ] **Step 4: Run tests to verify they pass**

```bash
cargo test -p nanobuild --lib tui::input_box -- --nocapture
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/input_box.rs
git commit -m "$(cat <<'EOF'
feat(tui): kill input text to the current logical line

Ctrl-U and Ctrl-K operate on the newline-delimited line, and at a
boundary they remove the adjacent newline the way Grok Build does.
EOF
)"
```

### Task 3: Undo and redo stack

**Files:**
- Modify: `crates/nanobuild/src/tui/input_box.rs`
- Test: `crates/nanobuild/src/tui/input_box.rs`

**Interfaces:**
- Consumes: Task 1–2 的所有突变方法；现有 `submit` / `clear` / `set_text` / `history` / `tab_complete` / `insert` / `insert_str` / `backspace` / `delete`。
- Produces:
  - `InputBox::undo(&mut self) -> bool`
  - `InputBox::redo(&mut self) -> bool`
  - `InputBox::can_undo(&self) -> bool`
  - `InputBox::can_redo(&self) -> bool`
  - 快照 `UndoEntry { buffer: String, cursor: usize, pending_cont: Option<String> }`
  - 深度上限 `UNDO_CAP = 100`
  - Insert 连续合成；空白 ↔ 非空白断开；Delete 连续合成；Kill / Replace 每下独立
  - `submit()`（含续行那次返回 `None`）清空 undo/redo
  - `clear()` / `set_text` / `history` / `tab_complete` 为 Replace
  - undo 后调用 `edit_live()` 与 `after_edit()`；不恢复 `hist_idx`

- [ ] **Step 1: Write the failing tests**

```rust
    #[test]
    fn consecutive_inserts_undo_as_one_step_until_whitespace() {
        let mut box_ = InputBox::default();
        for ch in "ab cd".chars() {
            box_.insert(ch);
        }
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "ab ");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "ab");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "");
        assert!(!box_.undo());
    }

    #[test]
    fn consecutive_backspaces_undo_as_one_step() {
        let mut box_ = InputBox::default();
        box_.insert_str("abcd");
        box_.backspace();
        box_.backspace();
        assert_eq!(box_.buffer(), "ab");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "abcd");
    }

    #[test]
    fn kill_steps_are_discrete() {
        let mut box_ = InputBox::default();
        box_.insert_str("git commit -m hello");
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        box_.delete_word_backward(WordStyle::WhitespaceDelimited);
        assert_eq!(box_.buffer(), "git commit ");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "git commit -m ");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "git commit -m hello");
    }

    #[test]
    fn clear_is_undoable_and_restores_pending_continuation() {
        let mut box_ = InputBox::default();
        for ch in "hello\\".chars() {
            box_.insert(ch);
        }
        assert!(box_.submit().is_none());
        box_.insert_str("world");
        box_.clear();
        assert!(box_.is_empty());
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "world");
        box_.insert_str("!");
        assert_eq!(box_.submit().as_deref(), Some("hello\nworld!"));
    }

    #[test]
    fn submit_clears_undo_history() {
        let mut box_ = InputBox::default();
        box_.insert_str("hello");
        assert!(box_.can_undo());
        assert_eq!(box_.submit().as_deref(), Some("hello"));
        assert!(!box_.can_undo());
        assert!(!box_.undo());
    }

    #[test]
    fn continuation_submit_clears_undo_history() {
        let mut box_ = InputBox::default();
        for ch in "hello\\".chars() {
            box_.insert(ch);
        }
        assert!(box_.submit().is_none());
        assert!(!box_.can_undo());
        box_.insert_str("world");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "");
    }

    #[test]
    fn redo_restores_undone_insert_and_new_edit_drops_redo() {
        let mut box_ = InputBox::default();
        box_.insert_str("ab");
        assert!(box_.undo());
        assert!(box_.can_redo());
        assert!(box_.redo());
        assert_eq!(box_.buffer(), "ab");
        assert!(!box_.can_redo());
        assert!(box_.undo());
        box_.insert('x');
        assert!(!box_.can_redo());
        assert_eq!(box_.buffer(), "x");
    }

    #[test]
    fn undo_stack_depth_is_capped_at_100() {
        let mut box_ = InputBox::default();
        for i in 0..105 {
            box_.insert_str(&format!("w{i} "));
        }
        let mut steps = 0;
        while box_.undo() {
            steps += 1;
        }
        assert_eq!(steps, 100);
    }

    #[test]
    fn history_replace_is_undoable_back_to_draft() {
        let mut box_ = InputBox::default();
        box_.insert_str("old");
        assert_eq!(box_.submit().as_deref(), Some("old"));
        box_.insert_str("draft");
        box_.history(-1);
        assert_eq!(box_.buffer(), "old");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "draft");
    }

    #[test]
    fn set_text_is_a_discrete_undo_step() {
        let mut box_ = InputBox::default();
        box_.insert_str("draft");
        box_.set_text("restored");
        assert_eq!(box_.buffer(), "restored");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "draft");
    }

    #[test]
    fn undo_restores_cursor_position() {
        let mut box_ = InputBox::default();
        box_.insert_str("abcd");
        box_.move_left();
        box_.move_left();
        box_.insert('X');
        assert_eq!(box_.buffer(), "abXcd");
        assert_eq!(box_.cursor(), 3);
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "abcd");
        assert_eq!(box_.cursor(), 2);
    }

    #[test]
    fn cursor_motion_breaks_insert_batch() {
        let mut box_ = InputBox::default();
        box_.insert('a');
        box_.insert('b');
        box_.move_left();
        box_.insert('X');
        assert_eq!(box_.buffer(), "aXb");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "ab");
        assert!(box_.undo());
        assert_eq!(box_.buffer(), "");
    }
```

`clear_is_undoable_and_restores_pending_continuation` 依赖：续行 `submit` 清空 undo 后，随后插入的 `world` 是新 Insert；`clear` 是 Replace，undo 应回到 `world` 且 `pending_cont` 仍为 `hello`。若实现把 `pending_cont` 漏出快照，最后 `submit` 会变成 `"world!"` 而不是 `"hello\nworld!"`。

- [ ] **Step 2: Run tests to verify they fail**

```bash
cargo test -p nanobuild --lib tui::input_box::tests::consecutive_inserts_undo -- --nocapture
```

Expected: FAIL，`undo` 未定义。

- [ ] **Step 3: Write the minimal implementation**

在 `HISTORY_CAP` 旁增加 `const UNDO_CAP: usize = 100;` 以及：

```rust
#[derive(Clone)]
struct UndoEntry {
    buffer: String,
    cursor: usize,
    pending_cont: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MutationKind {
    Insert,
    Delete,
    Kill,
    Replace,
}

struct UndoState {
    stack: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
    last_kind: Option<MutationKind>,
    last_cursor: usize,
    last_insert_ws: bool,
}

impl Default for UndoState {
    fn default() -> Self {
        Self {
            stack: Vec::new(),
            redo: Vec::new(),
            last_kind: None,
            last_cursor: 0,
            last_insert_ws: false,
        }
    }
}
```

`InputBox` 增加字段 `undo: UndoState`（`#[derive(Default)]` 仍然成立）。

把所有突变改成 `pre_mutate` / `post_mutate`。核心：

```rust
    fn snapshot(&self) -> UndoEntry {
        UndoEntry {
            buffer: self.buffer.clone(),
            cursor: self.cursor,
            pending_cont: self.pending_cont.clone(),
        }
    }

    fn restore(&mut self, entry: UndoEntry) {
        self.buffer = entry.buffer;
        self.cursor = entry.cursor;
        self.pending_cont = entry.pending_cont;
        self.undo.last_kind = None;
        self.undo.last_cursor = self.cursor;
        self.edit_live();
        self.after_edit();
    }

    fn pre_mutate(&mut self, kind: MutationKind) {
        self.edit_live();
        let should_push = match self.undo.last_kind {
            None => true,
            Some(prev) => {
                prev != kind
                    || self.cursor != self.undo.last_cursor
                    || matches!(kind, MutationKind::Kill | MutationKind::Replace)
            }
        };
        if should_push {
            self.undo.stack.push(self.snapshot());
            if self.undo.stack.len() > UNDO_CAP {
                self.undo.stack.remove(0);
            }
        }
        self.undo.redo.clear();
        self.undo.last_kind = Some(kind);
    }

    fn post_mutate(&mut self) {
        self.undo.last_cursor = self.cursor;
        self.after_edit();
    }

    pub fn undo(&mut self) -> bool {
        let Some(entry) = self.undo.stack.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.undo.redo.push(current);
        self.restore(entry);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(entry) = self.undo.redo.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.undo.stack.push(current);
        self.restore(entry);
        true
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.undo.redo.is_empty()
    }
```

接线规则（保持现有公开方法签名）：

- `insert` / `insert_str`：见下方完整函数。`insert_str` 在 `filtered` 为空时仍直接 return。
- `backspace` / `delete`：光标在端点时不 `pre_mutate`（不压栈），但仍调用现有的 `edit_live()`，以免历史浏览中在行首退格时不再退出浏览。否则 `pre_mutate(Delete)`。
- `delete_word_*` / `kill_to_line_*`：把原来的 `edit_live(); ...; after_edit();` 换成 `pre_mutate(Kill); ...; post_mutate();`。空操作（边界相等）在 `pre_mutate` 之前 return。
- `set_text` / `tab_complete` / `history`：**不要** `post_mutate`。`after_edit()` 会把 `slash_dismissed` 设回 `false`，而这三处今天依赖 `slash_dismissed = true`（或 tab 自己的 false）。改为 `pre_mutate(Replace)`，改 buffer/cursor，再 `self.undo.last_cursor = self.cursor`。
- `clear`：若 `is_empty()` 且 `cursor == 0` 则只重置 hist/slash 字段；否则 `pre_mutate(Replace)` 再清空，可用 `post_mutate`（clear 本来就把 `slash_dismissed = false`）。
- `submit`：在 `take` buffer 之后 `self.undo = UndoState::default();`，无论返回 `None` 还是 `Some`。

`insert` / `insert_str` 最终形态：

```rust
    pub fn insert(&mut self, ch: char) {
        if self.undo.last_kind == Some(MutationKind::Insert)
            && self.undo.last_insert_ws != ch.is_whitespace()
        {
            self.undo.last_kind = None;
        }
        self.pre_mutate(MutationKind::Insert);
        self.buffer.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
        self.undo.last_insert_ws = ch.is_whitespace();
        self.post_mutate();
    }

    pub fn insert_str(&mut self, s: &str) {
        let filtered: String = s
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
            .collect();
        if filtered.is_empty() {
            return;
        }
        if let Some(first) = filtered.chars().next() {
            if self.undo.last_kind == Some(MutationKind::Insert)
                && self.undo.last_insert_ws != first.is_whitespace()
            {
                self.undo.last_kind = None;
            }
        }
        self.pre_mutate(MutationKind::Insert);
        self.buffer.insert_str(self.cursor, &filtered);
        self.cursor += filtered.len();
        if let Some(last) = filtered.chars().last() {
            self.undo.last_insert_ws = last.is_whitespace();
        }
        self.post_mutate();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            self.edit_live();
            return;
        }
        self.pre_mutate(MutationKind::Delete);
        let prev = self.buffer[..self.cursor]
            .chars()
            .next_back()
            .map(|c| c.len_utf8())
            .unwrap_or(0);
        let start = self.cursor - prev;
        self.buffer.replace_range(start..self.cursor, "");
        self.cursor = start;
        self.post_mutate();
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.buffer.len() {
            self.edit_live();
            return;
        }
        self.pre_mutate(MutationKind::Delete);
        let next = self.buffer[self.cursor..]
            .chars()
            .next()
            .map(|c| c.len_utf8())
            .unwrap_or(0);
        self.buffer
            .replace_range(self.cursor..self.cursor + next, "");
        self.post_mutate();
    }

    pub fn tab_complete(&mut self) {
        let Some(entry) = self.selected_slash() else {
            return;
        };
        self.pre_mutate(MutationKind::Replace);
        self.buffer = entry.tab.to_string();
        self.cursor = self.buffer.len();
        self.slash_idx = 0;
        self.slash_dismissed = false;
        self.undo.last_cursor = self.cursor;
    }

    pub fn history(&mut self, delta: i32) {
        if self.overlay_open() || self.history.is_empty() || delta == 0 {
            return;
        }
        let len = self.history.len();
        match self.hist_idx {
            None => {
                if delta > 0 {
                    return;
                }
                self.pre_mutate(MutationKind::Replace);
                self.hist_draft = Some(self.buffer.clone());
                let back = (-delta) as usize;
                self.hist_idx = Some(len.saturating_sub(back).min(len - 1));
            }
            Some(idx) => {
                let next = idx as i32 + delta;
                if next >= len as i32 {
                    self.pre_mutate(MutationKind::Replace);
                    self.hist_idx = None;
                    self.buffer = self.hist_draft.take().unwrap_or_default();
                    self.cursor = self.buffer.len();
                    self.slash_dismissed = true;
                    self.undo.last_cursor = self.cursor;
                    return;
                }
                self.pre_mutate(MutationKind::Replace);
                self.hist_idx = Some(next.max(0) as usize);
            }
        }
        if let Some(idx) = self.hist_idx {
            if let Some(line) = self.history.get(idx) {
                self.buffer = line.clone();
                self.cursor = self.buffer.len();
                self.slash_dismissed = true;
                self.undo.last_cursor = self.cursor;
            }
        }
    }

    pub fn submit(&mut self) -> Option<String> {
        let raw = std::mem::take(&mut self.buffer);
        self.cursor = 0;
        self.hist_idx = None;
        self.hist_draft = None;
        self.undo = UndoState::default();

        let line = if !self.slash_dismissed && slash_visible(&raw) {
            match self.entry_for(&raw) {
                Some(entry) => entry.command.to_string(),
                None => raw,
            }
        } else {
            raw
        };
        self.slash_idx = 0;
        self.slash_dismissed = false;

        if let Some(part) = split_continuation(&line) {
            self.pending_cont = Some(match self.pending_cont.take() {
                Some(buf) => format!("{buf}\n{part}"),
                None => part,
            });
            return None;
        }

        let text = match self.pending_cont.take() {
            Some(buf) => format!("{buf}\n{line}"),
            None => line,
        };
        if !text.is_empty() {
            self.remember(text.clone());
        }
        Some(text)
    }

    pub fn set_text(&mut self, text: &str) {
        self.pre_mutate(MutationKind::Replace);
        self.buffer = text
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
            .collect();
        self.cursor = self.buffer.len();
        self.slash_idx = 0;
        self.slash_dismissed = true;
        self.pending_cont = None;
        self.undo.last_cursor = self.cursor;
    }

    pub fn clear(&mut self) {
        if self.is_empty() && self.cursor == 0 {
            self.hist_idx = None;
            self.hist_draft = None;
            self.slash_idx = 0;
            self.slash_dismissed = false;
            return;
        }
        self.pre_mutate(MutationKind::Replace);
        self.buffer.clear();
        self.cursor = 0;
        self.hist_idx = None;
        self.hist_draft = None;
        self.slash_idx = 0;
        self.slash_dismissed = false;
        self.pending_cont = None;
        self.post_mutate();
    }
```

词/行 kill 方法把 `edit_live(); ...; after_edit();` 换成 `pre_mutate(MutationKind::Kill); ...; self.post_mutate();`。空操作仍在调用 `pre_mutate` 之前 return。

- [ ] **Step 4: Run tests to verify they pass**

```bash
cargo test -p nanobuild --lib tui::input_box -- --nocapture
```

Expected: PASS，包括 Task 1–2 旧测试，以及现有 `history_load_dismisses_slash_overlay` / `paste_refreshes_edit_state_once`。若 `clear_is_undoable_and_restores_pending_continuation` 失败，检查 `UndoEntry.pending_cont` 是否在 `clear` 的 `pre_mutate` 里被快照。若 `history_load_dismisses_slash_overlay` 失败，说明 `history` 误走了 `post_mutate`→`after_edit`。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/input_box.rs
git commit -m "$(cat <<'EOF'
feat(tui): snapshot input edits for undo and redo

Batch consecutive inserts and deletes, keep kills and replaces discrete,
and drop the stack on submit so a new prompt cannot resurrect the last one.
EOF
)"
```

### Task 4: Route readline keys in the TUI

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`
- Test: `crates/nanobuild/src/tui/app.rs` (`mod tests`)

**Interfaces:**
- Consumes: Task 1–3 的 `InputBox` 方法、`WordStyle`、`undo`/`redo`。
- Produces:
  - `handle_crossterm` 不再吞掉除 Ctrl-C / 空 Ctrl-D / 权限 Ctrl-F 以外的 CONTROL 键。
  - 输入焦点下的按键映射见 spec 表（Ctrl-A/E/B/F/H/W/U/K/P/N、Alt-B/F/D、Ctrl-←/→、Ctrl-Backspace、Ctrl-Z、Cmd-Z、Ctrl-Shift-Z、裸 `\u{0002}` / `\u{0006}`）。
  - 权限 / rewind / picker 打开时，带 CONTROL/ALT/SUPER/META 的 `Char` 不得当作 `y`/`a`/`n` 或数字。
  - 映射表以外的 CONTROL/ALT/SUPER/META 字符键吞掉，不得插入。
  - Ctrl-C 始终 `InputEvent::CtrlC`。Ctrl-D 仅 `input.is_empty()` 时 `Eof`。
  - Cmd 修饰认 `SUPER` 或 `META`。`Char('z')` + SHIFT + Ctrl/Cmd 也是 redo。

- [ ] **Step 1: Write the failing tests**

把 `ctrl_c_and_ctrl_d_always_become_input_events` 改成两个测试，并追加新测试：

```rust
    #[test]
    fn ctrl_c_always_becomes_ctrl_c() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('x'));
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC)
        ));
        assert_eq!(v.input.buffer(), "x");
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC)
        ));
    }

    #[test]
    fn ctrl_d_is_eof_only_when_input_is_empty() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(InputEvent::Eof)
        ));
        v.handle_crossterm(key('x'));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .is_none());
        assert_eq!(v.input.buffer(), "");
    }

    #[test]
    fn ctrl_a_e_w_edit_the_input_box() {
        let mut v = TuiView::headless_for_test(80, 24);
        for ch in "git hello-world".chars() {
            v.handle_crossterm(key(ch));
        }
        v.handle_crossterm(key_mod(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(v.input.cursor(), 0);
        v.handle_crossterm(key_mod(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert_eq!(v.input.cursor(), "git hello-world".len());
        v.handle_crossterm(key_mod(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(v.input.buffer(), "git ");
    }

    #[test]
    fn permission_ctrl_f_still_toggles_expansion() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(!v.permission.as_ref().unwrap().expanded);
        v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert!(v.permission.as_ref().unwrap().expanded);
    }

    #[test]
    fn permission_ctrl_a_does_not_submit_accept() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('a'), KeyModifiers::CONTROL))
            .is_none());
        assert!(v.permission.is_some());
    }

    #[test]
    fn ctrl_z_undoes_typed_text() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('a'));
        v.handle_crossterm(key('b'));
        v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(v.input.buffer(), "");
        v.handle_crossterm(key_mod(
            KeyCode::Char('Z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert_eq!(v.input.buffer(), "ab");
        v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(v.input.buffer(), "");
        v.handle_crossterm(key_mod(
            KeyCode::Char('z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert_eq!(v.input.buffer(), "ab");
        v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::SUPER));
        assert_eq!(v.input.buffer(), "");
    }

    #[test]
    fn unmapped_ctrl_char_is_not_inserted() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('x'));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('l'), KeyModifiers::CONTROL))
            .is_none());
        assert_eq!(v.input.buffer(), "x");
    }

    #[test]
    fn rewind_ctrl_n_does_not_confirm_no() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_rewind_overlay(Some(RewindOverlay::confirm(2, "latest turn")));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('n'), KeyModifiers::CONTROL))
            .is_none());
        assert!(v.rewind.is_some());
    }
```

删除旧测试名 `ctrl_c_and_ctrl_d_always_become_input_events`，否则会双定义。

- [ ] **Step 2: Run tests to verify they fail**

```bash
cargo test -p nanobuild --lib tui::app::tests::ctrl_a_e_w_edit_the_input_box -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::ctrl_d_is_eof_only_when_input_is_empty -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::permission_ctrl_a_does_not_submit_accept -- --nocapture
```

Expected:
- `ctrl_a_e_w_edit_the_input_box`：光标/buffer 不变（CONTROL 被吞）。
- `ctrl_d_is_eof_only_when_input_is_empty`：非空时仍返回 `Eof`。
- `permission_ctrl_a_does_not_submit_accept`：返回 `Some(Line("a"))`。
- `rewind_ctrl_n_does_not_confirm_no`：当前返回 `Some(RewindCancel)`。
- `unmapped_ctrl_char_is_not_inserted`：**现在就会过**（顶层 CONTROL 把 Ctrl-L 吞掉）。它不是本步的失败锚点；去掉拦截后若 Char 臂不看修饰键，这个测试会变成失败。Step 3 必须带着修饰键过滤一起落地，Step 4 再确认它仍过。

- [ ] **Step 3: Write the minimal implementation**

0. 在 `app.rs` 顶部 `use super::{ ... InputBox, ...}` 中加入 `WordStyle`。

1. 替换 `handle_crossterm` 里整段 `CONTROL` 提前匹配为：

```rust
            Event::Key(key) if self.copy_permission_selection_if_requested(&key) => None,
            Event::Key(key) if ctrl_char(&key, 'f') && self.permission.is_some() => {
                if let Some(state) = self.permission.as_mut() {
                    state.expanded = !state.expanded;
                    state.body_scroll = 0;
                    self.permission_text_selection = None;
                }
                None
            }
            Event::Key(key) if ctrl_char(&key, 'c') => Some(InputEvent::CtrlC),
            Event::Key(key) if ctrl_char(&key, 'd') && self.input.is_empty() => {
                Some(InputEvent::Eof)
            }
```

2. 在 `app.rs` 的 `is_copy_chord` 旁增加：

```rust
fn ctrl_char(key: &KeyEvent, expected: char) -> bool {
    matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&expected))
        && key.modifiers.contains(KeyModifiers::CONTROL)
}

fn overlay_blocks_modified_char(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char(_))
        && key.modifiers.intersects(
            KeyModifiers::CONTROL
                | KeyModifiers::ALT
                | KeyModifiers::SUPER
                | KeyModifiers::META,
        )
}

fn has_edit_modifier(key: &KeyEvent) -> bool {
    key.modifiers.intersects(
        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
    )
}
```

3. `handle_permission_key` / `handle_rewind_key` / `handle_session_picker_key` 在 `match key.code` 之前：

```rust
        if overlay_blocks_modified_char(&key) {
            return None;
        }
```

`handle_rewind_key` 的 `Char('k'|'j')` 导航同样被这条挡住 Ctrl-K/J，符合 spec。

4. **不要**在 `handle_slash_key` 再写一套 Ctrl-P/N。斜杠未匹配键已经 `_ => self.handle_key(key)`，会进到 `handle_input_key` 的 `apply_readline_key`；`input_move_vertical` 在 `overlay_open()` 时走 `move_slash`。

5. 在 `handle_input_key` 开头调用 `if self.apply_readline_key(&key) { return None; }`。实现 `apply_readline_key`：

```rust
    fn apply_readline_key(&mut self, key: &KeyEvent) -> bool {
        let mods = key.modifiers;
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let alt = mods.contains(KeyModifiers::ALT);
        let super_ = mods.intersects(KeyModifiers::SUPER | KeyModifiers::META);
        match key.code {
            KeyCode::Char('\u{0002}') if mods.is_empty() => self.input.move_left(),
            KeyCode::Char('\u{0006}') if mods.is_empty() => self.input.move_right(),
            KeyCode::Char('a' | 'A') if ctrl => self.input.move_home(),
            KeyCode::Char('e' | 'E') if ctrl => self.input.move_end(),
            KeyCode::Char('b' | 'B') if ctrl => self.input.move_left(),
            KeyCode::Char('f' | 'F') if ctrl => self.input.move_right(),
            KeyCode::Char('h' | 'H') if ctrl => self.input.backspace(),
            KeyCode::Char('d' | 'D') if ctrl => self.input.delete(),
            KeyCode::Char('w' | 'W') if ctrl => {
                self.input
                    .delete_word_backward(WordStyle::WhitespaceDelimited);
            }
            KeyCode::Char('u' | 'U') if ctrl => self.input.kill_to_line_start(),
            KeyCode::Char('k' | 'K') if ctrl => self.input.kill_to_line_end(),
            KeyCode::Char('b' | 'B') if alt => self.input.move_word_left(WordStyle::Small),
            KeyCode::Char('f' | 'F') if alt => self.input.move_word_right(WordStyle::Small),
            KeyCode::Char('d' | 'D') if alt || super_ => {
                self.input.delete_word_forward(WordStyle::Small);
            }
            KeyCode::Left if ctrl || alt => self.input.move_word_left(WordStyle::Small),
            KeyCode::Right if ctrl || alt => self.input.move_word_right(WordStyle::Small),
            KeyCode::Backspace if ctrl || alt => {
                self.input.delete_word_backward(WordStyle::Small);
            }
            KeyCode::Char('p' | 'P') if ctrl => self.input_move_vertical(-1),
            KeyCode::Char('n' | 'N') if ctrl => self.input_move_vertical(1),
            KeyCode::Char('Z') if ctrl || super_ => {
                let _ = self.input.redo();
            }
            KeyCode::Char('z') if (ctrl || super_) && mods.contains(KeyModifiers::SHIFT) => {
                let _ = self.input.redo();
            }
            KeyCode::Char('z') if ctrl || super_ => {
                let _ = self.input.undo();
            }
            _ => return false,
        }
        true
    }

    fn input_move_vertical(&mut self, delta: i32) {
        if self.input.overlay_open() {
            self.input.move_slash(delta);
        } else if self.input.is_multiline() {
            self.input.move_vertical(delta);
        } else {
            self.input.history(delta);
        }
    }
```

`handle_input_key` 的 Up/Down 改成调用 `input_move_vertical`，避免三处复制。

`handle_input_key` 的字符插入臂必须同时拒绝修饰键，否则放开 CONTROL 拦截后 Ctrl-L 会插入 `l`：

```rust
    fn handle_input_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        if self.apply_readline_key(&key) {
            return None;
        }
        match key.code {
            // …现有 Enter / Backspace / Delete / Tab / 方向键 / Home / End 保持不变…
            KeyCode::Char(c) if !c.is_control() && !has_edit_modifier(&key) => {
                self.input.insert(c);
                None
            }
            _ => None,
        }
    }
```

`apply_readline_key` 必须在 match 之前调用。Task 5 会删掉这里的 `KeyCode::Esc` 臂；本任务先留着。

注意：`Char('d')` + CONTROL 在非空时由 `apply_readline_key` 删除；空时在 `handle_crossterm` 已变成 `Eof`，不会到达这里。`handle_scrollback_key` 的字母落入输入框条件已经要求修饰键为空或仅 SHIFT，Ctrl-A 在滚动区仍是空操作，符合 spec。

- [ ] **Step 4: Run tests to verify they pass**

```bash
cargo test -p nanobuild --lib tui::app::tests::ctrl_a_e_w_edit_the_input_box -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::ctrl_d_is_eof_only_when_input_is_empty -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::ctrl_c_always_becomes_ctrl_c -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::permission_ctrl_f_still_toggles_expansion -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::permission_ctrl_a_does_not_submit_accept -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::ctrl_z_undoes_typed_text -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::unmapped_ctrl_char_is_not_inserted -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::rewind_ctrl_n_does_not_confirm_no -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::permission_keys_and_enter_ignored -- --nocapture
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "$(cat <<'EOF'
feat(tui): route readline chords into the input box

Stop swallowing non-whitelisted Ctrl keys, keep permission Ctrl-F and
empty Ctrl-D, and block modified overlay letters from firing Allow.
EOF
)"
```

### Task 5: Esc double-press clear and rewind

**Files:**
- Modify: `crates/nanobuild/src/tui/transcript.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/input_box.rs`（仅增加 `#[cfg(test)] history_len`）
- Test: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Consumes: `InputBox::clear` / `is_empty` / `overlay_open` / `dismiss_slash` / `undo`；`TranscriptEntry::User`；现有 `toast`、`Focus`、`InputEvent::Line`。
- Produces:
  - `TranscriptModel::has_user_entry(&self) -> bool`
  - `const ESC_DOUBLE_PRESS_TTL: Duration = Duration::from_millis(800)`
  - `enum EscArm { Clear, Rewind }`
  - `enum EscPolicy { NotEsc, Handled(Option<InputEvent>) }`（不要 `Option<Option<InputEvent>>`）
  - `struct PendingEsc { arm: EscArm, until: Instant }`
  - `TuiView.pending_esc: Option<PendingEsc>`
  - 无修饰 Esc 按 spec 优先级 1–7 处理
  - 第二次 Rewind 返回 `Some(InputEvent::Line("/rewind".into()))`，不走 `InputBox::submit`
  - 取消 Clear arm 时清掉 `press again to clear` toast
  - `set_input` / `clear_input` / `set_permission_ask` / `set_permission_preview` / `set_rewind_overlay` / `set_session_picker` 取消 arm
  - `handle_scrollback_key` 的 `Esc | Tab` 臂改成只处理 `Tab`；Esc 全部由 `try_handle_esc_policy` 消费

- [ ] **Step 1: Write the failing tests**

在 `app.rs` tests 中追加。toast 文案钉死 `"press again to clear"`。过期测试改 `v.pending_esc` 的 `until`，不 `sleep`。

```rust
    #[test]
    fn slash_escape_dismisses_overlay_without_clearing() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('/'));
        assert!(v.input.overlay_open());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(!v.input.overlay_open());
        assert_eq!(v.input.buffer(), "/");
        assert!(v.pending_esc.is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert_eq!(v.input.buffer(), "/");
        assert!(matches!(
            v.pending_esc.as_ref().map(|pending| pending.arm),
            Some(EscArm::Clear)
        ));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.input_is_empty());
    }

    #[test]
    fn esc_esc_clears_draft_after_hint() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key('i'));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert_eq!(v.input.buffer(), "hi");
        let _ = v.draw();
        assert!(buffer_has(&v, "press again to clear"));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.input_is_empty());
        assert!(v.pending_esc.is_none());
    }

    #[test]
    fn expired_clear_arm_does_not_clear_on_next_esc() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.pending_esc.as_mut().unwrap().until = Instant::now() - Duration::from_secs(1);
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert_eq!(v.input.buffer(), "h");
        assert!(matches!(v.pending_esc.as_ref().map(|p| p.arm), Some(EscArm::Clear)));
    }

    #[test]
    fn typing_cancels_clear_arm_and_toast() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.handle_crossterm(key('i'));
        assert!(v.pending_esc.is_none());
        assert_eq!(v.input.buffer(), "hi");
        let _ = v.draw();
        assert!(!buffer_has(&v, "press again to clear"));
    }

    #[test]
    fn empty_prompt_esc_esc_emits_rewind_when_user_exists() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("hello");
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.pending_esc.is_some());
        let _ = v.draw();
        assert!(!buffer_has(&v, "press again to clear"));
        assert_eq!(
            v.handle_crossterm(key_code(KeyCode::Esc)),
            Some(InputEvent::Line("/rewind".into()))
        );
        assert!(v.input.buffer().is_empty());
        assert_eq!(v.input.history_len(), 0);
    }

    #[test]
    fn empty_session_esc_esc_does_not_rewind() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.pending_esc.is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.pending_esc.is_none());
    }

    #[test]
    fn system_only_transcript_does_not_rewind() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.system("hello", SystemKind::Info);
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.pending_esc.is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    }

    #[test]
    fn scrollback_esc_with_draft_returns_to_input() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("hello");
        let _ = v.draw();
        v.handle_crossterm(key('x'));
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert_eq!(v.focus, Focus::Input);
        assert_eq!(v.input.buffer(), "x");
        assert!(v.pending_esc.is_none());
    }

    #[test]
    fn scrollback_esc_esc_rewinds_when_empty_with_user() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("hello");
        let _ = v.draw();
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(
            v.handle_crossterm(key_code(KeyCode::Esc)),
            Some(InputEvent::Line("/rewind".into()))
        );
    }

    #[test]
    fn ctrl_z_restores_draft_cleared_by_esc_esc() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key('i'));
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(v.input_is_empty());
        v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(v.input.buffer(), "hi");
    }
```

在 `InputBox` 增加测试辅助（Task 5 实现时一并加上）：

```rust
    #[cfg(test)]
    pub fn history_len(&self) -> usize {
        self.history.len()
    }
```

- [ ] **Step 2: Run tests to verify they fail**

```bash
cargo test -p nanobuild --lib tui::app::tests::esc_esc_clears_draft_after_hint -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::empty_prompt_esc_esc_emits_rewind_when_user_exists -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::scrollback_esc_esc_rewinds_when_empty_with_user -- --nocapture
```

Expected: FAIL。当前输入焦点 Esc 是空操作；滚动区第一次 Esc 会回到 Input。

- [ ] **Step 3: Write the minimal implementation**

`transcript.rs` 的 `impl TranscriptModel`：

```rust
    pub fn has_user_entry(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry, TranscriptEntry::User { .. }))
    }
```

`app.rs`：

```rust
const ESC_DOUBLE_PRESS_TTL: Duration = Duration::from_millis(800);
const ESC_CLEAR_HINT: &str = "press again to clear";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscArm {
    Clear,
    Rewind,
}

enum EscPolicy {
    NotEsc,
    Handled(Option<InputEvent>),
}

struct PendingEsc {
    arm: EscArm,
    until: Instant,
}
```

`TuiView` 增加 `pending_esc: Option<PendingEsc>`，在 `new()` 里设 `None`。

```rust
    fn cancel_esc_arm(&mut self) {
        if matches!(self.pending_esc.as_ref().map(|pending| pending.arm), Some(EscArm::Clear)) {
            if self
                .toast
                .as_ref()
                .is_some_and(|toast| toast.text == ESC_CLEAR_HINT)
            {
                self.toast = None;
            }
        }
        self.pending_esc = None;
    }

    fn arm_esc(&mut self, arm: EscArm, now: Instant) {
        self.pending_esc = Some(PendingEsc {
            arm,
            until: now + ESC_DOUBLE_PRESS_TTL,
        });
        if arm == EscArm::Clear {
            self.toast(ESC_CLEAR_HINT, ESC_DOUBLE_PRESS_TTL);
        }
    }

    fn try_handle_esc_policy(&mut self, key: &KeyEvent) -> EscPolicy {
        if key.code != KeyCode::Esc || !key.modifiers.is_empty() {
            self.cancel_esc_arm();
            return EscPolicy::NotEsc;
        }
        let now = Instant::now();
        if let Some(pending) = self.pending_esc.take() {
            if now <= pending.until {
                return EscPolicy::Handled(match pending.arm {
                    EscArm::Clear => {
                        self.input.clear();
                        self.toast = None;
                        None
                    }
                    EscArm::Rewind => Some(InputEvent::Line("/rewind".into())),
                });
            }
        }
        let has_draft = !self.input.is_empty();
        let has_user = self.transcript.has_user_entry();
        match (has_draft, self.focus, has_user) {
            (true, Focus::Input, _) => self.arm_esc(EscArm::Clear, now),
            (true, Focus::Scrollback, _) => self.focus = Focus::Input,
            (false, _, true) => self.arm_esc(EscArm::Rewind, now),
            (false, Focus::Scrollback, false) => self.focus = Focus::Input,
            (false, Focus::Input, false) => {}
        }
        EscPolicy::Handled(None)
    }
```

`dispatch_key`：

```rust
    fn dispatch_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        if self.permission.is_some() {
            self.cancel_esc_arm();
            return self.handle_permission_key(key);
        }
        if self.rewind.is_some() {
            self.cancel_esc_arm();
            return self.handle_rewind_key(key);
        }
        if self.session_picker.is_some() {
            self.cancel_esc_arm();
            return self.handle_session_picker_key(key);
        }
        if self.slash_card_open() && key.code == KeyCode::Esc && key.modifiers.is_empty() {
            self.input.dismiss_slash();
            return None;
        }
        match self.try_handle_esc_policy(&key) {
            EscPolicy::Handled(outcome) => return outcome,
            EscPolicy::NotEsc => {}
        }
        if self.slash_card_open() {
            return self.handle_slash_key(key);
        }
        self.handle_key(key)
    }
```

从 `handle_input_key` **删除** `KeyCode::Esc` 分支。`handle_slash_key` 的 Esc 分支可留作死代码防护，但 `dispatch_key` 已先处理斜杠 Esc，进不到那里。

把 `handle_scrollback_key` 的组合臂改成只处理 Tab（不要留下 `Esc | Tab`）：

```rust
            KeyCode::Tab => {
                self.focus = Focus::Input;
                None
            }
```

`set_input` / `clear_input` / `set_permission_ask` / `set_permission_preview` / `set_rewind_overlay` / `set_session_picker` 开头调用 `self.cancel_esc_arm()`。

`handle_crossterm` 的 Paste 在写入前 `cancel_esc_arm()`。

- [ ] **Step 4: Run tests to verify they pass**

```bash
cargo test -p nanobuild --lib tui::app::tests::slash_escape_dismisses_overlay_without_clearing -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::esc_esc_clears_draft_after_hint -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::expired_clear_arm_does_not_clear_on_next_esc -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::typing_cancels_clear_arm_and_toast -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::empty_prompt_esc_esc_emits_rewind_when_user_exists -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::empty_session_esc_esc_does_not_rewind -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::system_only_transcript_does_not_rewind -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::scrollback_esc_with_draft_returns_to_input -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::scrollback_esc_esc_rewinds_when_empty_with_user -- --nocapture
cargo test -p nanobuild --lib tui::app::tests::ctrl_z_restores_draft_cleared_by_esc_esc -- --nocapture
```

Expected: PASS。

现有 `resume_picker_escape_closes_without_submitting` 与权限 Esc 测试必须仍然通过：overlay 路径先 `cancel_esc_arm` 再走原 handler。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/input_box.rs
git commit -m "$(cat <<'EOF'
feat(tui): clear drafts or rewind with Esc Esc

Arm a toast-backed clear when the prompt has text, and a silent rewind
when it is empty and the transcript already has a user turn.
EOF
)"
```

### Task 6: Format, lint, and TUI regression

**Files:**
- Modify: 仅当 fmt/clippy 需要碰 Task 1–5 已改文件
- Test: `crates/nanobuild/src/tui/**`

**Interfaces:**
- Consumes: Task 1–5 的公开 API。
- Produces: 格式化、无警告、`tui::` 测试全绿。

- [ ] **Step 1: Format**

```bash
cargo fmt --all
```

Expected: 退出码 0。

- [ ] **Step 2: Run the TUI test suite**

```bash
cargo test -p nanobuild --lib tui::
```

Expected: 全部 PASS。若失败，只修本计划引入的回归，不要顺手改无关测试。

- [ ] **Step 3: Clippy**

```bash
cargo clippy -p nanobuild --all-targets -- -D warnings
```

Expected: 退出码 0。Task 5 已使用 `EscPolicy`，不应再出现 `type_complexity`。若还有新警告，只修本计划引入的。

- [ ] **Step 4: Commit formatting or lint-only edits if any**

若 Step 1–3 没有 diff：

```bash
git status --short
```

Expected: 干净（允许未跟踪的 `CHANGELOG.md`）。不要提交它。

若有 diff：

```bash
git add crates/nanobuild/src/tui/input_box.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/transcript.rs
git commit -m "$(cat <<'EOF'
chore(tui): format and satisfy clippy for readline input
EOF
)"
```

---

## Spec coverage (self-review)

| Spec 要求 | 任务 |
| --- | --- |
| WordStyle + 词删除/移动 | Task 1 |
| Ctrl-U/K 逻辑行 kill 与边界换行 | Task 2 |
| undo 分批、cap 100、pending_cont、submit 清栈、clear/history Replace | Task 3 |
| 光标恢复、移动光标后插入断开分批 | Task 3 |
| CONTROL 白名单、映射表、Ctrl-D 空/非空、Ctrl-C、权限 Ctrl-F、浮层修饰键 | Task 4 |
| 未映射 Ctrl-L 不插入；Cmd-Z；`z`+SHIFT redo | Task 4 |
| rewind Ctrl-N 不确认 No | Task 4 |
| Ctrl-Z / Cmd-Z / Ctrl-Shift-Z | Task 4（TUI）+ Task 3（引擎） |
| Esc 优先级、800ms、toast 文案、`/rewind` Line、滚动区分流 | Task 5 |
| 斜杠 Esc 关卡后第二次才 arm Clear | Task 5 |
| 仅 System、无 User 不打开 rewind | Task 5 |
| `set_permission_preview` 取消 arm | Task 5 |
| Esc-Esc 清空可 undo | Task 5 `ctrl_z_restores_draft_cleared_by_esc_esc` |
| 不引入 textarea、不新增 InputEvent、不改 session_ui rewind | 全任务 |
| fmt / tui tests / clippy -D warnings | Task 6 |

## Review follow-up (2026-09-07)

对照 spec 与 `app.rs` / `input_box.rs` / Grok `classify_key_event` 二次审核后补上：

1. 放开 CONTROL 拦截后，现有 `Char(c) if !c.is_control()` 会把 Ctrl-L 等打进缓冲；Task 4 必须同时过滤修饰键。
2. 部分终端对 Ctrl-Shift-Z 报 `Char('z')` + SHIFT，不只是 `Char('Z')`。
3. `history` / `set_text` / `tab_complete` 不能走 `post_mutate`→`after_edit`，否则斜杠浮层会在换稿后重新打开。
4. `handle_scrollback_key` 今天是 `Esc | Tab` 一条臂，不能只「删掉 Esc」而不写出 Tab 替换。
5. `has_user_entry` 必须用 User 变体，不能用 `entries.is_empty()`；补 System-only 测试。
