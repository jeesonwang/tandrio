# TUI `@` 提及芯片 Grok 路径色 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** 输入框里的 `@token` 按 Grok file-ref 上色：`@` `DIM`、路径 `TOOL_PATH`、合法 `:range` 数字 `TOOL_NUMBER`，无紫底。

**Architecture:** `file_mentions::mention_chip_parts` 用现有 `mention_filter_needle` 拆 `@` / path / `:` / range。`layout_input` 按 grapheme 把 `Option<MentionChipPart>` 画成 span。`mention_chip_ranges` 与附件解析不动。

**Tech Stack:** 现有 ratatui；不新增 crate、不新增主题 token。颜色：`DIM` `#6A6A6A`、`TOOL_PATH` `#A7D7A0`、`TOOL_NUMBER` `#7DD3FC`、`FG` `#E6E6E6`。

**Spec:** [2026-09-16-tui-mention-chip-style-design.md](../specs/2026-09-16-tui-mention-chip-style-design.md)

## Global Constraints

- 完整相对路径，不缩短、不显示成文件名。
- 所有空白分隔的 `@token` 都上色（打字中的 `@src` 也是），与 `mention_chip_ranges` 一致。
- `Style::fg(rgb(...))`；不设 `bg`；不加 `Modifier::DIM` / bold / underline。`DIM` 是 RGB，不是 ANSI dim。
- 不改 `@` 下拉、buffer / JSONL、芯片删除、提交附件、`shell::session::mentions`。
- 不 `pub` `parse_range_suffix`。不合并 shell 那份 range 解析。
- 不上色 `foo@bar`。输入框聚焦描边仍 `INPUT_FOCUS`。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。测试：`cargo test -p nanobuild --lib --offline <filter>`。
- 每个任务单独提交；不要 `git add .`。
- crate 名是 `nanobuild`。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/nanobuild/src/tui/file_mentions.rs` | `MentionChipPart`、`mention_chip_parts`；复用 `mention_filter_needle` |
| `crates/nanobuild/src/tui/app.rs` | `layout_input` / `push_input_span` 按 part 上色；绘制单测 |

`crates/nanobuild/src/tui/input_box.rs` 的 `mention_chip_ranges` **不要动**。

执行顺序：**T1 → T2**。

---

### Task 1: `mention_chip_parts` 拆分

**Files:**
- Modify: `crates/nanobuild/src/tui/file_mentions.rs`（`mention_filter_needle` 之后；同文件 `tests`）

**Interfaces:**
- Consumes: 现有 `mention_filter_needle`（内部 `strip_trailing_range` / `parse_range_suffix`）
- Produces:

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MentionChipPart {
    At,
    Path,
    RangeSep,
    Range,
}

pub(crate) fn mention_chip_parts(token: &str) -> Vec<(&str, MentionChipPart)>
```

- [ ] **Step 1: 写失败单测**

在 `mention_filter_needle_strips_at_and_trailing_range` 后面加：

```rust
    #[test]
    fn mention_chip_parts_splits_at_path_and_range() {
        use MentionChipPart::{At, Path, Range, RangeSep};
        assert_eq!(
            mention_chip_parts("@src/main.rs"),
            vec![("@", At), ("src/main.rs", Path)]
        );
        assert_eq!(
            mention_chip_parts("@src/main.rs:10-50"),
            vec![
                ("@", At),
                ("src/main.rs", Path),
                (":", RangeSep),
                ("10-50", Range)
            ]
        );
        assert_eq!(
            mention_chip_parts("@src/main.rs:10"),
            vec![("@", At), ("src/main.rs", Path), (":", RangeSep), ("10", Range)]
        );
        for token in [
            "@src/main.rs:foo",
            "@src/main.rs:0-1",
            "@src/main.rs:",
            "@src/main.rs:10-",
            "@src/main.rs:10-3",
        ] {
            let rest = token.strip_prefix('@').unwrap();
            assert_eq!(
                mention_chip_parts(token),
                vec![("@", At), (rest, Path)],
                "{token}"
            );
        }
        assert_eq!(
            mention_chip_parts("@foo:bar:2"),
            vec![("@", At), ("foo:bar", Path), (":", RangeSep), ("2", Range)]
        );
        assert_eq!(mention_chip_parts("@"), vec![("@", At)]);
        assert!(mention_chip_parts("src/main.rs").is_empty());
        assert_eq!(mention_filter_needle("@src/a.rs:10-50"), "src/a.rs");
        assert_eq!(
            mention_chip_parts("@@foo"),
            vec![("@", At), ("@foo", Path)]
        );
    }
```

- [ ] **Step 2: 跑测确认失败**

Run:

```bash
cargo test -p nanobuild --lib --offline mention_chip_parts_splits_at_path_and_range -- --nocapture
```

Expected: 编译失败 `cannot find function \`mention_chip_parts\``（或 `MentionChipPart`）。

- [ ] **Step 3: 最小实现**

放在 `mention_filter_needle` 后面。不要 `pub` `parse_range_suffix`。不要自己再写 rsplit。

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MentionChipPart {
    At,
    Path,
    RangeSep,
    Range,
}

pub(crate) fn mention_chip_parts(token: &str) -> Vec<(&str, MentionChipPart)> {
    let Some(rest) = token.strip_prefix('@') else {
        return Vec::new();
    };
    let mut parts = vec![("@", MentionChipPart::At)];
    if rest.is_empty() {
        return parts;
    }
    let path = mention_filter_needle(token);
    if let Some(suffix) = rest
        .strip_prefix(path)
        .and_then(|s| s.strip_prefix(':'))
        .filter(|s| !s.is_empty())
    {
        parts.push((path, MentionChipPart::Path));
        parts.push((":", MentionChipPart::RangeSep));
        parts.push((suffix, MentionChipPart::Range));
    } else {
        parts.push((rest, MentionChipPart::Path));
    }
    parts
}
```

`path == rest`（非法 / 半截 range）时 `strip_prefix(path)` 得到 `""`，再 `strip_prefix(':')` 为 `None`，走 Path 整段。合法 range 时 `mention_filter_needle` 已经用 `rsplit_once` 剥掉最后一段。

- [ ] **Step 4: 跑测确认通过**

Run:

```bash
cargo test -p nanobuild --lib --offline mention_chip_parts_splits_at_path_and_range mention_filter_needle -- --nocapture
```

Expected: PASS。`mention_filter_needle` 回归也过。

- [ ] **Step 5: 提交**

```bash
git add crates/nanobuild/src/tui/file_mentions.rs
git commit -m "feat(tui): split @ mention tokens into chip parts"
```

---

### Task 2: `layout_input` 按 part 上色

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`（`use super::file_mentions` 增加 `mention_chip_parts, MentionChipPart`；`layout_input`、`push_input_span`；`input_layout_paints_mention_tokens` 及同组绘制测试）

**Interfaces:**
- Consumes: Task 1 的 `mention_chip_parts` / `MentionChipPart`；现有 `mention_chip_ranges`
- Produces: `layout_input` 签名不变。`push_input_span(spans, text, part: Option<MentionChipPart>)`。芯片 span：`At`/`RangeSep` → `fg(rgb(DIM))`；`Path` → `fg(rgb(TOOL_PATH))`；`Range` → `fg(rgb(TOOL_NUMBER))`；皆 `bg=None`。`› ` / 续行缩进 / 非 token → `Span::raw`。

- [ ] **Step 1: 改失败单测**

把 helper 放在 `input_layout_paints_mention_tokens` 正上方（`mod tests` 内），然后替换该测试并在后面补用例。Span 的加粗/dim 位是 `add_modifier`。**不要**再找 content 等于整段 `@src/main.rs` 的单个 span。

```rust
    fn span_containing<'a>(line: &'a Line<'static>, needle: &str) -> &'a Span<'static> {
        line.spans
            .iter()
            .find(|span| span.content.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle:?} in {line:?}"))
    }

    fn assert_fg_only(span: &Span<'_>, color: (u8, u8, u8)) {
        assert_eq!(span.style.fg, Some(rgb(color)), "{span:?}");
        assert_eq!(span.style.bg, None, "{span:?}");
        assert!(
            !span.style.add_modifier.contains(Modifier::BOLD),
            "{span:?}"
        );
        assert!(
            !span.style.add_modifier.contains(Modifier::DIM),
            "{span:?}"
        );
        assert!(
            !span.style.add_modifier.contains(Modifier::UNDERLINED),
            "{span:?}"
        );
    }

    fn assert_no_input_focus_bg(layout: &InputLayout) {
        for (i, line) in layout.lines.iter().enumerate() {
            for span in &line.spans {
                assert_ne!(
                    span.style.bg,
                    Some(rgb(INPUT_FOCUS)),
                    "line {i} {span:?}"
                );
            }
        }
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn input_layout_paints_mention_tokens() {
        let layout = layout_input("@src/main.rs", "@src/main.rs".len(), 40, 1, "");
        let line = &layout.lines[0];
        assert_fg_only(span_containing(line, "@"), DIM);
        assert_fg_only(span_containing(line, "src/main.rs"), TOOL_PATH);
        assert_no_input_focus_bg(&layout);
        let prefix = line
            .spans
            .iter()
            .find(|span| span.content.contains('›'))
            .expect("prefix");
        assert_ne!(prefix.style.fg, Some(rgb(TOOL_PATH)), "{prefix:?}");
    }

    #[test]
    fn input_layout_paints_mention_surrounded_by_plain_text() {
        let buf = "see @src/a.rs x";
        let layout = layout_input(buf, buf.len(), 40, 1, "");
        let line = &layout.lines[0];
        let see = span_containing(line, "see");
        assert_ne!(see.style.fg, Some(rgb(TOOL_PATH)), "{see:?}");
        assert_ne!(see.style.fg, Some(rgb(DIM)), "{see:?}");
        assert_fg_only(span_containing(line, "@"), DIM);
        assert_fg_only(span_containing(line, "src/a.rs"), TOOL_PATH);
        let tail = span_containing(line, " x");
        assert_ne!(tail.style.fg, Some(rgb(TOOL_PATH)), "{tail:?}");
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_paints_two_mention_chips() {
        let buf = "@a.rs @b.rs";
        let layout = layout_input(buf, buf.len(), 40, 1, "");
        let line = &layout.lines[0];
        assert_fg_only(span_containing(line, "a.rs"), TOOL_PATH);
        assert_fg_only(span_containing(line, "b.rs"), TOOL_PATH);
        let gap = line
            .spans
            .iter()
            .find(|span| span.content == " ")
            .expect("space between chips");
        assert_ne!(gap.style.fg, Some(rgb(TOOL_PATH)), "{gap:?}");
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_paints_mention_line_range() {
        let buf = "@src/main.rs:2-3";
        let layout = layout_input(buf, buf.len(), 40, 1, "");
        let line = &layout.lines[0];
        assert_fg_only(span_containing(line, "@"), DIM);
        assert_fg_only(span_containing(line, "src/main.rs"), TOOL_PATH);
        assert_fg_only(span_containing(line, ":"), DIM);
        assert_fg_only(span_containing(line, "2-3"), TOOL_NUMBER);
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_keeps_partial_range_as_path() {
        let buf = "@src/main.rs:10-";
        let layout = layout_input(buf, buf.len(), 40, 1, "");
        let line = &layout.lines[0];
        assert_fg_only(span_containing(line, "src/main.rs:10-"), TOOL_PATH);
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.fg != Some(rgb(TOOL_NUMBER))),
            "{line:?}"
        );
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_keeps_mention_path_color_when_wrapped() {
        let buf = "@src/main.rs";
        let layout = layout_input(buf, buf.len(), 8, 2, "");
        assert_eq!(line_text(&layout.lines[0]), "› @src/m");
        assert_eq!(line_text(&layout.lines[1]), "  ain.rs");
        assert_fg_only(span_containing(&layout.lines[0], "@"), DIM);
        assert_fg_only(span_containing(&layout.lines[0], "src/m"), TOOL_PATH);
        assert_fg_only(span_containing(&layout.lines[1], "ain.rs"), TOOL_PATH);
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_does_not_paint_embedded_at() {
        let buf = "foo@bar";
        let layout = layout_input(buf, buf.len(), 40, 1, "");
        let line = &layout.lines[0];
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.fg != Some(rgb(TOOL_PATH))),
            "{line:?}"
        );
        assert_no_input_focus_bg(&layout);
    }
```

`span_containing` 找 `":"` 时，`src/main.rs` 不含冒号，合法 range 的 `:` 是独立 span，能命中。半截 `:10-` 整段在 Path 里，没有独立 `:` span。

- [ ] **Step 2: 跑测确认失败**

Run:

```bash
cargo test -p nanobuild --lib --offline input_layout_paints_mention -- --nocapture
```

Expected: FAIL。旧绘制仍是整段 `FG` + `INPUT_FOCUS` bg，`assert_fg_only(..., DIM)` 或 `bg=None` 对不上。

- [ ] **Step 3: 改 `layout_input` / `push_input_span`**

`app.rs` 顶部 import 改成：

```rust
use super::file_mentions::{
    filter_mention_files, list_mention_files, mention_chip_parts, MentionChipPart,
};
```

把 `layout_input` 里的 `in_chip: bool` 换成 part。在 `layout_input` 正上方加：

```rust
fn mention_part_at(
    buffer: &str,
    chips: &[(usize, usize)],
    index: usize,
) -> Option<MentionChipPart> {
    let &(start, end) = chips.iter().find(|&&(s, e)| index >= s && index < e)?;
    let token = &buffer[start..end];
    let rel = index - start;
    let mut off = 0;
    for (piece, part) in mention_chip_parts(token) {
        let next = off + piece.len();
        if rel < next {
            return Some(part);
        }
        off = next;
    }
    None
}

fn mention_span_style(part: Option<MentionChipPart>) -> Style {
    match part {
        None => Style::default(),
        Some(MentionChipPart::At | MentionChipPart::RangeSep) => {
            Style::default().fg(rgb(DIM))
        }
        Some(MentionChipPart::Path) => Style::default().fg(rgb(TOOL_PATH)),
        Some(MentionChipPart::Range) => Style::default().fg(rgb(TOOL_NUMBER)),
    }
}
```

`layout_input` 主体改这些点（其余 wrapping / ghost / cursor 原样）：

```rust
    let chips = mention_chip_ranges(buffer);
    // ...
    let mut rows: Vec<Vec<(String, Option<MentionChipPart>)>> = (0..=row)
        .map(|r| {
            vec![(
                if r == 0 { prefix } else { continuation }.to_string(),
                None,
            )]
        })
        .collect();
    for ((index, grapheme), &(_, row, col)) in buffer.grapheme_indices(true).zip(&stops) {
        if grapheme == "\n" {
            continue;
        }
        let text = if grapheme == "\t" {
            " ".repeat(input_grapheme_width(grapheme, col).min(content_width))
        } else if UnicodeWidthStr::width(grapheme) > content_width {
            "�".to_string()
        } else {
            grapheme.to_string()
        };
        push_input_span(&mut rows[row], text, mention_part_at(buffer, &chips, index));
    }
    // ... cursor / viewport 不变 ...
            let mut line_spans: Vec<Span> = spans
                .iter()
                .filter(|(text, _)| !text.is_empty())
                .map(|(text, part)| {
                    let style = mention_span_style(*part);
                    if *part == None {
                        Span::raw(text.clone())
                    } else {
                        Span::styled(text.clone(), style)
                    }
                })
                .collect();
```

`*part == None` 在 `Option` 上会 warn。写成：

```rust
                .map(|(text, part)| match part {
                    None => Span::raw(text.clone()),
                    Some(_) => Span::styled(text.clone(), mention_span_style(*part)),
                })
```

替换 `push_input_span`：

```rust
fn push_input_span(
    spans: &mut Vec<(String, Option<MentionChipPart>)>,
    text: impl Into<String>,
    part: Option<MentionChipPart>,
) {
    let text = text.into();
    if text.is_empty() {
        return;
    }
    if let Some((existing, existing_part)) = spans.last_mut() {
        if *existing_part == part {
            existing.push_str(&text);
            return;
        }
    }
    spans.push((text, part));
}
```

不要给芯片 span 设 `bg`。不要动 `mention_chip_ranges`、下拉 `slash_row`、`complete_mention`。

- [ ] **Step 4: 跑测确认通过**

Run:

```bash
cargo test -p nanobuild --lib --offline input_layout_paints_mention input_layout_keeps_mention input_layout_keeps_partial input_layout_does_not_paint_embedded mention_chip_parts mention_backspace_deletes_whole_chip mention_enter_inserts_at_rel_path -- --nocapture
```

Expected: PASS。绘制新测 + 芯片删除 / Tab 插入回归都过。

若 `span_containing(line, ":")` 误命中别的 span，把 range 测试改成按 spans 顺序取：prefix、`@`、path、`:`、`2-3`。

- [ ] **Step 5: 提交**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "feat(tui): paint mention chips like Grok file refs"
```

---

## Spec coverage

| Spec | Task |
| --- | --- |
| §3 `@` DIM、路径 TOOL_PATH、无 bg | T2 |
| §3 合法 `:10-50` 冒号 DIM、数字 TOOL_NUMBER（含 `-`） | T2 `input_layout_paints_mention_line_range` |
| §3 打字中 `@src` 也上色 | T2 画所有 `mention_chip_ranges` token；buffer `@src/main.rs` 不依赖 completed 标志 |
| §4 `mention_chip_parts` 算法 / 最后一段 `:` / 半截 range / 无 `@` / `@@foo` | T1 |
| §4 `foo@bar` 不上色 | T2 `input_layout_does_not_paint_embedded_at` |
| §5 不改 `mention_chip_ranges`、不碰 shell mentions | Global + 提交只 add 列出的文件 |
| §6 折行 `inner_width=8` `max_rows=2` | T2 `input_layout_keeps_mention_path_color_when_wrapped` |
| §6 前后文本、两颗芯片 | T2 |
| 芯片删除 / Tab 插入 | T2 Step 4 回归，不改行为测试 |
