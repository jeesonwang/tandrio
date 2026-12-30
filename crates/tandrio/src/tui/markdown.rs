use std::ops::Range;

use unicode_width::UnicodeWidthStr;

use super::syntax_highlight::highlight_code_lines;
use super::wrap::wrap_spans;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalColor {
    Indexed(u8),
    Rgb(u8, u8, u8),
    // Styled spans can outlive a theme switch. Keep syntax and diff colors
    // distinct from the literal RGB values emitted by terminal programs.
    Syntax(u8, u8, u8),
    DiffInsertBg,
    DiffDeleteBg,
    DiffInsertFocusBg,
    DiffDeleteFocusBg,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpanRole {
    #[default]
    Plain,
    InlineCode,
    CodeBlock,
    Link,
    ToolPrompt,
    ToolPath,
    #[allow(dead_code)]
    ToolDiffMeta,
    #[allow(dead_code)]
    ToolDiffHunk,
    ToolDiffInsert,
    ToolDiffDelete,
    ToolNumber,
    ToolCommand,
    ToolArgument,
    ToolString,
    ToolVariable,
    ToolOperator,
    ToolKeyword,
    ToolComment,
    ToolMatch,
    ToolAuxiliary,
    ToolIndicator,
    AgentIndicator,
    AgentReplyIndicator,
    AgentLabel,
    ToolRunning,
    ToolFailed,
    StreamingCursor,
    StreamingTail,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpanStyle {
    pub role: SpanRole,
    pub fg: Option<TerminalColor>,
    pub bg: Option<TerminalColor>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
    pub dim: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdSpan {
    pub text: String,
    pub style: SpanStyle,
    pub source_range: Option<Range<u64>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MdLine {
    pub spans: Vec<MdSpan>,
    pub heading: bool,
    pub hanging_indent: usize,
    pub code: Option<CodeLine>,
    pub source_anchor: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodeLine {
    pub language: Option<String>,
    pub last: bool,
}

/// Markdown spans at the default width used by parser tests.
#[cfg(test)]
pub fn parse_markdown(src: &str) -> Vec<Vec<MdSpan>> {
    parse_markdown_lines(src, 80)
        .into_iter()
        .map(|line| line.spans)
        .collect()
}

pub(crate) fn parse_markdown_lines(src: &str, width: usize) -> Vec<MdLine> {
    let lines = src_lines(src);
    let mut rows = Vec::new();
    let mut i = 0;
    let inherited = SpanStyle::default();

    while i < lines.len() {
        let line = lines[i];
        if line.text.starts_with("```") {
            if let Some(close) = (i + 1..lines.len()).find(|&k| lines[k].text.starts_with("```")) {
                let language = line.text[3..].split_whitespace().next().unwrap_or("");
                let body = &lines[i + 1..close];
                let raw: Vec<_> = body.iter().map(|line| line.text).collect();
                for (index, (line, highlighted)) in body
                    .iter()
                    .zip(highlight_code_lines(language, &raw))
                    .enumerate()
                {
                    let mut spans = highlighted;
                    for span in &mut spans {
                        span.style.role = SpanRole::CodeBlock;
                        if let Some(range) = &mut span.source_range {
                            range.start += line.start as u64;
                            range.end += line.start as u64;
                        }
                    }
                    if spans.is_empty() {
                        spans.push(code_block_span(*line));
                    }
                    rows.push(MdLine {
                        spans,
                        heading: false,
                        hanging_indent: 0,
                        code: Some(CodeLine {
                            language: (index == 0).then(|| language.to_string()),
                            last: index + 1 == body.len(),
                        }),
                        source_anchor: None,
                    });
                }
                i = close + 1;
                continue;
            }

            // Unclosed fence: opener and all following lines are raw Plain.
            // Do not parse headings, lists, or inline markup in the body.
            for line in lines.iter().copied().skip(i) {
                rows.push(MdLine {
                    spans: vec![plain_line_span(line)],
                    heading: false,
                    hanging_indent: 0,
                    code: None,
                    source_anchor: None,
                });
            }
            break;
        }

        if let Some((prefix_len, rest)) = strip_heading(line.text) {
            let style = SpanStyle {
                bold: true,
                ..inherited
            };
            rows.push(MdLine {
                spans: parse_inline(rest, line.start + prefix_len, style),
                heading: true,
                hanging_indent: 0,
                code: None,
                source_anchor: None,
            });
            i += 1;
            continue;
        }

        if let Some((prefix, rest)) = strip_list_prefix(line.text) {
            let mut spans = vec![MdSpan {
                text: prefix.to_string(),
                style: inherited,
                source_range: None,
            }];
            spans.extend(parse_inline(rest, line.start + prefix.len(), inherited));
            rows.push(MdLine {
                spans,
                heading: false,
                hanging_indent: UnicodeWidthStr::width(prefix),
                code: None,
                source_anchor: None,
            });
            i += 1;
            continue;
        }

        if line.text.contains('|') {
            if let Some((table, consumed)) = render_table(&lines[i..], width) {
                rows.extend(table);
                i += consumed;
                continue;
            }
        }

        rows.push(MdLine {
            spans: parse_inline(line.text, line.start, inherited),
            heading: false,
            hanging_indent: 0,
            code: None,
            source_anchor: None,
        });
        i += 1;
    }

    rows
}

#[derive(Clone, Copy)]
struct SrcLine<'a> {
    text: &'a str,
    start: usize,
}

#[derive(Clone, Copy)]
enum CellAlignment {
    Left,
    Center,
    Right,
}

fn table_cells(line: SrcLine<'_>) -> Option<Vec<SrcLine<'_>>> {
    let text = line.text.trim_start();
    let base = line.start + line.text.len() - text.len();
    let text = text.trim_end();
    let bytes = text.as_bytes();
    let mut cells = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 1,
            b'`' => {
                if let Some(end) = find_byte(bytes, i + 1, b'`') {
                    i = end;
                }
            }
            b'|' => {
                if i > 0 {
                    cells.push(trim_cell(&text[start..i], base + start));
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start == 0 {
        return None;
    }
    if start < text.len() {
        cells.push(trim_cell(&text[start..], base + start));
    }
    (!cells.is_empty()).then_some(cells)
}

fn trim_cell(text: &str, start: usize) -> SrcLine<'_> {
    let trimmed = text.trim_start();
    SrcLine {
        text: trimmed.trim_end(),
        start: start + text.len() - trimmed.len(),
    }
}

fn cell_alignment(cell: SrcLine<'_>) -> Option<CellAlignment> {
    let dashes = cell.text.trim_matches(':');
    if dashes.is_empty() || !dashes.bytes().all(|byte| byte == b'-') {
        return None;
    }
    let left = cell.text.starts_with(':');
    let right = cell.text.ends_with(':');
    if dashes.len() + usize::from(left) + usize::from(right) != cell.text.len() {
        return None;
    }
    Some(match (left, right) {
        (true, true) => CellAlignment::Center,
        (false, true) => CellAlignment::Right,
        _ => CellAlignment::Left,
    })
}

fn render_table(lines: &[SrcLine<'_>], width: usize) -> Option<(Vec<MdLine>, usize)> {
    let header = table_cells(*lines.first()?)?;
    let alignment = table_cells(*lines.get(1)?)?
        .into_iter()
        .map(cell_alignment)
        .collect::<Option<Vec<_>>>()?;
    let columns = header.len();
    if columns != alignment.len() {
        return None;
    }
    let available = width.saturating_sub(3 * (columns - 1));
    let mut rows = vec![parse_table_row(header, true)];
    let mut row_anchors = vec![lines[0].start as u64];
    for line in &lines[2..] {
        if line.text.starts_with("```") {
            break;
        }
        let Some(cells) = table_cells(*line).filter(|cells| cells.len() <= columns) else {
            break;
        };
        rows.push(parse_table_row(cells, false));
        row_anchors.push(line.start as u64);
    }
    let consumed = rows.len() + 1;
    let readable: usize = (0..columns)
        .map(|column| {
            rows.iter()
                .filter_map(|row| row.get(column))
                .map(|cell| cell_width(cell).clamp(2, 6))
                .max()
                .unwrap_or(2)
        })
        .sum();
    if available < readable {
        return Some((render_table_records(&rows, width, &row_anchors), consumed));
    }
    let widths = table_widths(&rows, columns, available);
    let mut rendered = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let first = rendered.len();
        render_table_row(row, &widths, &alignment, &mut rendered);
        if let Some(line) = rendered.get_mut(first) {
            line.source_anchor = Some(row_anchors[index]);
        }
        if index == 0 {
            let rule = widths
                .iter()
                .map(|width| "─".repeat(*width))
                .collect::<Vec<_>>()
                .join("─┼─");
            rendered.push(MdLine {
                spans: vec![table_chrome(rule)],
                heading: false,
                hanging_indent: 0,
                code: None,
                source_anchor: None,
            });
        }
    }
    Some((rendered, consumed))
}

fn render_table_records(
    rows: &[Vec<Vec<MdSpan>>],
    width: usize,
    row_anchors: &[u64],
) -> Vec<MdLine> {
    let header = &rows[0];
    let mut rendered = Vec::new();
    for (index, row) in rows.iter().enumerate().skip(1) {
        rendered.push(MdLine {
            spans: vec![table_chrome(format!("Row {index}"))],
            heading: false,
            hanging_indent: 0,
            code: None,
            source_anchor: Some(row_anchors[index]),
        });
        for (column, label) in header.iter().enumerate() {
            let mut spans = label.clone();
            // Repeated field names are display labels, not positions in the table header.
            for span in &mut spans {
                span.source_range = None;
            }
            spans.push(table_chrome(": ".into()));
            if let Some(value) = row.get(column) {
                spans.extend(value.iter().cloned());
            }
            // Empty cells can carry an empty source span, which wrapping omits.
            // Retain its position independently of the visible label and value.
            let source_anchor = Some(
                spans
                    .iter()
                    .filter_map(|span| span.source_range.as_ref().map(|range| range.start))
                    .min()
                    .unwrap_or(row_anchors[index]),
            );
            rendered.push(MdLine {
                spans,
                heading: false,
                hanging_indent: (cell_width(label) + 2).min(width / 3),
                code: None,
                source_anchor,
            });
        }
        if index + 1 < rows.len() {
            rendered.push(MdLine {
                spans: Vec::new(),
                heading: false,
                hanging_indent: 0,
                code: None,
                source_anchor: None,
            });
        }
    }
    if rows.len() == 1 {
        for label in header {
            rendered.push(MdLine {
                spans: label.clone(),
                heading: false,
                hanging_indent: 0,
                code: None,
                source_anchor: None,
            });
        }
    }
    rendered
}

fn parse_table_row(cells: Vec<SrcLine<'_>>, bold: bool) -> Vec<Vec<MdSpan>> {
    let style = SpanStyle {
        bold,
        ..SpanStyle::default()
    };
    cells
        .into_iter()
        .map(|cell| {
            parse_inline(cell.text, cell.start, style)
                .into_iter()
                .flat_map(unescape_table_pipes)
                .collect()
        })
        .collect()
}

fn unescape_table_pipes(mut span: MdSpan) -> Vec<MdSpan> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (slash, _) in span.text.match_indices("\\|") {
        if span.text.as_bytes()[..slash]
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count()
            % 2
            != 0
        {
            continue;
        }
        if slash > start {
            parts.push(MdSpan {
                text: span.text[start..slash].to_string(),
                style: span.style,
                source_range: span
                    .source_range
                    .as_ref()
                    .map(|range| range.start + start as u64..range.start + slash as u64),
            });
        }
        start = slash + 1;
    }
    if start > 0 {
        span.text.drain(..start);
        if let Some(range) = span.source_range.as_mut() {
            range.start += start as u64;
        }
    }
    parts.push(span);
    parts
}

fn table_widths(rows: &[Vec<Vec<MdSpan>>], columns: usize, available: usize) -> Vec<usize> {
    let mut desired = vec![2; columns];
    for row in rows {
        for (width, cell) in desired.iter_mut().zip(row) {
            *width = (*width).max(cell_width(cell));
        }
    }
    let mut lower = 2;
    let mut upper = available;
    // Share limited width across columns, capping the longest columns first.
    while lower < upper {
        let cap = lower + (upper - lower).div_ceil(2);
        let total = desired.iter().map(|&width| width.min(cap)).sum::<usize>();
        if total <= available {
            lower = cap;
        } else {
            upper = cap - 1;
        }
    }
    let mut remaining = available - desired.iter().map(|&width| width.min(lower)).sum::<usize>();
    desired
        .into_iter()
        .map(|width| {
            if width > lower && remaining > 0 {
                remaining -= 1;
                lower + 1
            } else {
                width.min(lower)
            }
        })
        .collect()
}

fn render_table_row(
    row: &[Vec<MdSpan>],
    widths: &[usize],
    alignment: &[CellAlignment],
    rendered: &mut Vec<MdLine>,
) {
    let mut wrapped: Vec<_> = row
        .iter()
        .zip(widths)
        .map(|(cell, width)| wrap_spans(cell, *width).into_iter())
        .collect();
    let height = wrapped
        .iter()
        .map(ExactSizeIterator::len)
        .max()
        .unwrap_or(0)
        .max(1);
    for _ in 0..height {
        let mut spans = Vec::new();
        for (index, (&width, &alignment)) in widths.iter().zip(alignment).enumerate() {
            if index > 0 {
                spans.push(table_chrome(" │ ".into()));
            }
            let cell = wrapped
                .get_mut(index)
                .and_then(Iterator::next)
                .unwrap_or_default();
            let padding = width.saturating_sub(cell_width(&cell));
            let left = match alignment {
                CellAlignment::Left => 0,
                CellAlignment::Center => padding / 2,
                CellAlignment::Right => padding,
            };
            if left > 0 {
                spans.push(table_chrome(" ".repeat(left)));
            }
            spans.extend(cell);
            if index + 1 < widths.len() && padding > left {
                spans.push(table_chrome(" ".repeat(padding - left)));
            }
        }
        rendered.push(MdLine {
            spans,
            heading: false,
            hanging_indent: 0,
            code: None,
            source_anchor: None,
        });
    }
}

fn cell_width(spans: &[MdSpan]) -> usize {
    spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.text.as_str()))
        .sum()
}

fn table_chrome(text: String) -> MdSpan {
    MdSpan {
        text,
        style: SpanStyle {
            dim: true,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn src_lines(src: &str) -> Vec<SrcLine<'_>> {
    let mut lines = Vec::new();
    let mut start = 0;
    while start < src.len() {
        let rel = src[start..].find('\n').unwrap_or(src.len() - start);
        let mut end = start + rel;
        let next = if start + rel < src.len() {
            start + rel + 1
        } else {
            src.len()
        };
        if end > start && src.as_bytes()[end - 1] == b'\r' {
            end -= 1;
        }
        lines.push(SrcLine {
            text: &src[start..end],
            start,
        });
        start = next;
    }
    lines
}

fn code_block_span(line: SrcLine<'_>) -> MdSpan {
    line_span(line, SpanRole::CodeBlock)
}

fn plain_line_span(line: SrcLine<'_>) -> MdSpan {
    line_span(line, SpanRole::Plain)
}

fn line_span(line: SrcLine<'_>, role: SpanRole) -> MdSpan {
    MdSpan {
        text: line.text.to_string(),
        style: SpanStyle {
            role,
            ..SpanStyle::default()
        },
        source_range: Some(byte_range(line.start, line.start + line.text.len())),
    }
}

fn strip_heading(line: &str) -> Option<(usize, &str)> {
    for prefix in ["### ", "## ", "# "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return Some((prefix.len(), rest));
        }
    }
    None
}

fn strip_list_prefix(line: &str) -> Option<(&str, &str)> {
    if let Some(rest) = line.strip_prefix("- ") {
        return Some(("- ", rest));
    }
    if let Some(rest) = line.strip_prefix("* ") {
        return Some(("* ", rest));
    }
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > 0 && i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1] == b' ' {
        return Some((&line[..i + 2], &line[i + 2..]));
    }
    None
}

fn parse_inline(s: &str, base: usize, inherited: SpanStyle) -> Vec<MdSpan> {
    let mut spans = Vec::new();
    let mut plain_start = 0;
    let mut i = 0;
    let bytes = s.as_bytes();

    while i < bytes.len() {
        if bytes[i] == b'`' {
            if let Some(end) = find_byte(bytes, i + 1, b'`') {
                if end > i + 1 {
                    flush_plain(
                        &s[plain_start..i],
                        base + plain_start,
                        inherited,
                        &mut spans,
                    );
                    spans.push(MdSpan {
                        text: s[i + 1..end].to_string(),
                        style: SpanStyle {
                            role: SpanRole::InlineCode,
                            ..inherited
                        },
                        source_range: Some(byte_range(base + i + 1, base + end)),
                    });
                    i = end + 1;
                    plain_start = i;
                    continue;
                }
            }
        }

        if bytes[i] == b'[' {
            if let Some((label_start, label_end, end)) = find_link(s, i) {
                flush_plain(
                    &s[plain_start..i],
                    base + plain_start,
                    inherited,
                    &mut spans,
                );
                let mut inner =
                    parse_inline(&s[label_start..label_end], base + label_start, inherited);
                for span in &mut inner {
                    span.style.role = SpanRole::Link;
                }
                spans.extend(inner);
                // Keep the destination visible and selectable even without terminal hyperlinks.
                spans.push(MdSpan {
                    text: " (".into(),
                    style: inherited,
                    source_range: None,
                });
                spans.push(MdSpan {
                    text: s[label_end + 2..end - 1].to_string(),
                    style: inherited,
                    source_range: Some(byte_range(base + label_end + 2, base + end - 1)),
                });
                spans.push(MdSpan {
                    text: ")".into(),
                    style: inherited,
                    source_range: None,
                });
                i = end;
                plain_start = i;
                continue;
            }
        }

        if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            if let Some(end) = find_slice(bytes, i + 2, b"**") {
                if end > i + 2 {
                    flush_plain(
                        &s[plain_start..i],
                        base + plain_start,
                        inherited,
                        &mut spans,
                    );
                    let inner_style = SpanStyle {
                        bold: true,
                        ..inherited
                    };
                    spans.extend(parse_inline(&s[i + 2..end], base + i + 2, inner_style));
                    i = end + 2;
                    plain_start = i;
                    continue;
                }
            }
        }

        if bytes[i] == b'*' {
            if let Some(end) = find_byte(bytes, i + 1, b'*') {
                if end > i + 1 {
                    flush_plain(
                        &s[plain_start..i],
                        base + plain_start,
                        inherited,
                        &mut spans,
                    );
                    let inner_style = SpanStyle {
                        italic: true,
                        ..inherited
                    };
                    spans.extend(parse_inline(&s[i + 1..end], base + i + 1, inner_style));
                    i = end + 1;
                    plain_start = i;
                    continue;
                }
            }
        }

        i += utf8_len(bytes[i]);
    }

    flush_plain(&s[plain_start..], base + plain_start, inherited, &mut spans);
    if spans.is_empty() {
        spans.push(MdSpan {
            text: String::new(),
            style: inherited,
            source_range: Some(byte_range(base, base)),
        });
    }
    spans
}

fn flush_plain(text: &str, base: usize, style: SpanStyle, spans: &mut Vec<MdSpan>) {
    if text.is_empty() {
        return;
    }
    spans.push(MdSpan {
        text: text.to_string(),
        style,
        source_range: Some(byte_range(base, base + text.len())),
    });
}

fn find_link(s: &str, open: usize) -> Option<(usize, usize, usize)> {
    let rest = s.get(open + 1..)?;
    let rel = rest.find("](")?;
    let label_start = open + 1;
    let label_end = label_start + rel;
    if label_end == label_start {
        return None;
    }
    let url_start = label_end + 2;
    let close = s.get(url_start..)?.find(')')?;
    Some((label_start, label_end, url_start + close + 1))
}

fn find_byte(hay: &[u8], from: usize, needle: u8) -> Option<usize> {
    hay[from..]
        .iter()
        .position(|&b| b == needle)
        .map(|p| from + p)
}

fn find_slice(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from > hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first < 0xE0 {
        2
    } else if first < 0xF0 {
        3
    } else {
        4
    }
}

fn byte_range(start: usize, end: usize) -> Range<u64> {
    start as u64..end as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_cells_keep_pipes_and_source_offsets() {
        let src = "| Key | Value |\n| --- | --- |\n| 路径 | a\\|b |\n| Code | `c|d` |";
        let rows = parse_markdown_lines(src, 32);
        for (index, expected) in [(2, "路径a|b"), (3, "Codec|d")] {
            let cells: String = rows[index]
                .spans
                .iter()
                .filter(|span| span.source_range.is_some())
                .map(|span| {
                    let source = src_slice(src, span);
                    assert_eq!(source, span.text);
                    source
                })
                .collect();
            assert_eq!(cells, expected);
        }
    }

    #[test]
    fn bold_and_list_and_fence() {
        let src = "**hi**\n- item\n```\ncode **not**\n```\n";
        let rows = parse_markdown(src);
        assert!(rows[0][0].style.bold);
        assert_eq!(rows[0][0].style.role, SpanRole::Plain);
        assert_eq!(rows[0][0].text, "hi");
        assert!(rows[1].iter().any(|s| s.text.contains("item")));
        assert_eq!(rows[1][0].text, "- ");
        assert_eq!(rows[1][0].source_range, None);
        let code_line = rows
            .iter()
            .find(|row| row.iter().any(|s| s.text.contains("not")))
            .unwrap();
        assert!(code_line
            .iter()
            .all(|s| s.style.role == SpanRole::CodeBlock));
        assert!(code_line.iter().any(|s| s.text.contains("**not**")));
    }

    #[test]
    fn unclosed_fence_does_not_panic() {
        let rows = parse_markdown("```\nstill");
        assert!(!rows.is_empty());
    }

    #[test]
    fn fence_is_preformatted_plain_without_markers() {
        let src = "```bash\nexport KEY=1\ncode **not**\n```\n";
        let rows = parse_markdown(src);
        assert!(
            rows.iter().all(|row| {
                row.iter()
                    .all(|s| !s.text.contains('`') && s.text != "bash")
            }),
            "fence markers should not be emitted"
        );
        let lines: Vec<String> = rows
            .iter()
            .map(|row| row.iter().map(|s| s.text.as_str()).collect())
            .collect();
        assert_eq!(
            lines,
            vec!["export KEY=1".to_string(), "code **not**".to_string()]
        );
        assert!(rows
            .iter()
            .all(|row| row.iter().all(|s| s.style.role == SpanRole::CodeBlock)));
    }

    fn texts(row: &[MdSpan]) -> Vec<&str> {
        row.iter().map(|s| s.text.as_str()).collect()
    }

    fn src_slice<'a>(src: &'a str, span: &MdSpan) -> &'a str {
        let range = span
            .source_range
            .as_ref()
            .expect("body span must have source_range");
        let start = range.start as usize;
        let end = range.end as usize;
        &src[start..end]
    }

    #[test]
    fn mixed_inline_keeps_combined_styles_and_hides_delimiters() {
        let src = "plain **bold** and `code`";
        let rows = parse_markdown(src);
        assert_eq!(texts(&rows[0]), ["plain ", "bold", " and ", "code"]);
        assert_eq!(
            rows[0][0].style,
            SpanStyle {
                role: SpanRole::Plain,
                ..SpanStyle::default()
            }
        );
        assert_eq!(
            rows[0][1].style,
            SpanStyle {
                role: SpanRole::Plain,
                bold: true,
                ..SpanStyle::default()
            }
        );
        assert_eq!(
            rows[0][3].style,
            SpanStyle {
                role: SpanRole::InlineCode,
                ..SpanStyle::default()
            }
        );
        assert!(!rows[0]
            .iter()
            .any(|s| s.text.contains('*') || s.text.contains('`')));
        assert_eq!(src_slice(src, &rows[0][0]), "plain ");
        assert_eq!(src_slice(src, &rows[0][1]), "bold");
        assert_eq!(src_slice(src, &rows[0][3]), "code");
        assert_ne!(rows[0][3].style.role, SpanRole::Link);
        assert!(rows[0].iter().all(|s| s.style.role != SpanRole::Link));
    }

    #[test]
    fn link_keeps_destination_visible_and_selectable() {
        let src = "[label](http://example.com)";
        let rows = parse_markdown(src);
        assert_eq!(texts(&rows[0]), ["label", " (", "http://example.com", ")"]);
        assert_eq!(rows[0][0].style.role, SpanRole::Link);
        assert!(!rows[0][0].style.bold);
        assert_eq!(src_slice(src, &rows[0][0]), "label");
        let range = rows[0][0].source_range.as_ref().unwrap();
        assert!(!src[range.start as usize..range.end as usize].contains("http"));
        assert!(!src[range.start as usize..range.end as usize].contains('('));
    }

    #[test]
    fn heading_link_and_bold_link_keep_nested_modifiers() {
        let heading_src = "# [label](url)";
        let heading = parse_markdown(heading_src);
        assert_eq!(texts(&heading[0]), ["label", " (", "url", ")"]);
        assert_eq!(heading[0][0].style.role, SpanRole::Link);
        assert!(heading[0][0].style.bold);
        assert_eq!(src_slice(heading_src, &heading[0][0]), "label");

        let bold_src = "**[label](url)**";
        let bold = parse_markdown(bold_src);
        assert_eq!(texts(&bold[0]), ["label", " (", "url", ")"]);
        assert_eq!(bold[0][0].style.role, SpanRole::Link);
        assert!(bold[0][0].style.bold);
        assert!(!bold[0][0].style.italic);
        assert_eq!(src_slice(bold_src, &bold[0][0]), "label");
        let range = bold[0][0].source_range.as_ref().unwrap();
        assert!(!bold_src[range.start as usize..range.end as usize].contains("url"));
    }

    #[test]
    fn unclosed_inline_and_fence_degrade_to_plain_including_markers() {
        let inline_src = "**bold `code";
        let inline = parse_markdown(inline_src);
        let joined: String = inline[0].iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "**bold `code");
        assert!(inline[0]
            .iter()
            .all(|s| { s.style.role == SpanRole::Plain && !s.style.bold && !s.style.italic }));
        assert_eq!(src_slice(inline_src, &inline[0][0]), joined);

        let fence_src = "```\nstill";
        let fence = parse_markdown(fence_src);
        let joined: String = fence
            .iter()
            .flat_map(|row| row.iter().map(|s| s.text.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("```"), "{joined:?}");
        assert!(joined.contains("still"), "{joined:?}");
        assert!(fence
            .iter()
            .all(|row| row.iter().all(|s| s.style.role == SpanRole::Plain)));
    }

    #[test]
    fn unclosed_fence_with_bold_body_stays_plain_including_marker() {
        let src = "```\n**bold**";
        let rows = parse_markdown(src);
        assert_eq!(rows.len(), 2);
        assert_eq!(texts(&rows[0]), ["```"]);
        assert_eq!(texts(&rows[1]), ["**bold**"]);
        assert!(
            rows.iter().all(|row| {
                row.iter()
                    .all(|s| s.style.role == SpanRole::Plain && !s.style.bold && !s.style.italic)
            }),
            "unclosed fence must emit raw Plain, not parse body: {rows:?}"
        );
        assert_eq!(src_slice(src, &rows[0][0]), "```");
        assert_eq!(src_slice(src, &rows[1][0]), "**bold**");
    }

    #[test]
    fn list_markers_have_no_source_range() {
        let src = "- item\n1. numbered";
        let rows = parse_markdown(src);
        assert_eq!(rows[0][0].text, "- ");
        assert_eq!(rows[0][0].source_range, None);
        assert_eq!(src_slice(src, &rows[0][1]), "item");
        assert_eq!(rows[1][0].text, "1. ");
        assert_eq!(rows[1][0].source_range, None);
        assert_eq!(src_slice(src, &rows[1][1]), "numbered");
    }

    #[test]
    fn fenced_code_keeps_internal_spaces_and_indent() {
        let src = "```\n  keep  spaces\n```\n";
        let rows = parse_markdown(src);
        assert_eq!(rows[0][0].text, "  keep  spaces");
        assert_eq!(rows[0][0].style.role, SpanRole::CodeBlock);
        assert_eq!(src_slice(src, &rows[0][0]), "  keep  spaces");
    }

    #[test]
    fn markdown_does_not_emit_display_only_tool_roles() {
        let src = "› running failed `code` [link](url) **bold**\n- item\n```\n!~ failed\n```\n";
        let rows = parse_markdown(src);
        assert!(
            rows.iter().all(|row| {
                row.iter().all(|span| {
                    !matches!(
                        span.style.role,
                        SpanRole::ToolIndicator | SpanRole::ToolRunning | SpanRole::ToolFailed
                    )
                })
            }),
            "{rows:?}"
        );
    }
}
