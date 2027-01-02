use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionJoiner {
    Boundary,
    Newline,
    Space,
    Empty,
}

impl SelectionJoiner {
    fn text(self) -> &'static str {
        match self {
            Self::Boundary | Self::Newline => "\n",
            Self::Space => " ",
            Self::Empty => "",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SelectableLine {
    pub text: String,
    pub display_start: usize,
    pub joiner: SelectionJoiner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextPoint {
    pub line: usize,
    pub column: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextSelection {
    pub anchor: TextPoint,
    pub head: TextPoint,
}

impl TextSelection {
    pub(crate) fn ordered(self) -> (TextPoint, TextPoint) {
        if (self.anchor.line, self.anchor.column) <= (self.head.line, self.head.column) {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

pub(crate) fn point_for_column(
    selectable: &SelectableLine,
    line: usize,
    column: usize,
    exact: bool,
) -> Option<TextPoint> {
    let width = UnicodeWidthStr::width(selectable.text.as_str());
    let display_end = selectable.display_start.saturating_add(width);
    if width == 0 || (exact && (column < selectable.display_start || column >= display_end)) {
        return None;
    }
    Some(TextPoint {
        line,
        column: column.clamp(selectable.display_start, display_end.saturating_sub(1)),
    })
}

/// Keep padding distinct from the first and last cells until the drag direction
/// is known. The copy and paint paths still consume inclusive cell ranges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextHit {
    pub point: TextPoint,
    pub edge: Edge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edge {
    Before,
    Cell,
    After,
}

pub(crate) fn hit_line(line: &SelectableLine, index: usize, column: i32) -> Option<TextHit> {
    let col = column.max(0) as usize;
    let point = point_for_column(line, index, col, false)?;
    let edge = if column < 0 || col < point.column {
        Edge::Before
    } else if col > point.column {
        Edge::After
    } else {
        Edge::Cell
    };
    Some(TextHit { point, edge })
}

/// A blank row can't start a selection. While dragging, look back toward the
/// anchor so a border doesn't select anything beyond the pointer.
pub(crate) fn drag_hit<'a>(
    rows: Range<usize>,
    row: usize,
    column: i32,
    anchor: Option<TextHit>,
    line: impl Fn(usize) -> Option<&'a SelectableLine>,
) -> Option<TextHit> {
    if rows.is_empty() {
        return None;
    }
    let at = |i, x| hit_line(line(i)?, i, x);
    if rows.contains(&row) {
        if let Some(hit) = at(row, column) {
            return Some(hit);
        }
    }
    let origin = anchor?.point.line;
    if row >= origin {
        (origin..row.min(rows.end))
            .rev()
            .find_map(|i| at(i, i32::MAX))
    } else {
        (row.saturating_add(1).max(rows.start)..=origin).find_map(|i| at(i, -1))
    }
}

pub(crate) fn drag_range<'a>(
    anchor: TextHit,
    head: TextHit,
    line: impl Fn(usize) -> Option<&'a SelectableLine>,
) -> Option<TextSelection> {
    if anchor == head {
        return None;
    }
    let (first, last) = if anchor.point.line <= head.point.line {
        (anchor, head)
    } else {
        (head, anchor)
    };
    let mut start = first.point;
    let mut end = last.point;
    if start.line != end.line {
        // A drag starting after the last character starts on the next text
        // row. The inverse applies to a drag ending before the first cell.
        if first.edge == Edge::After {
            start = (start.line + 1..=end.line)
                .find_map(|i| point_for_column(line(i)?, i, 0, false))?;
        }
        if last.edge == Edge::Before {
            end = (start.line..end.line)
                .rev()
                .find_map(|i| point_for_column(line(i)?, i, usize::MAX, false))?;
        }
    }
    Some(TextSelection {
        anchor: start,
        head: end,
    })
}

pub(crate) fn word_at(text: &str, byte: usize) -> Option<Range<usize>> {
    text.split_word_bound_indices()
        .map(|(start, word)| start..start + word.len())
        .find(|range| range.contains(&byte))
}

/// Rejoin only soft wraps. Per-row byte offsets map the selected word back
/// onto the original display cells, including wide graphemes and indentation.
pub(crate) fn click_selection<'a>(
    point: TextPoint,
    count: u8,
    rows: Range<usize>,
    line: impl Fn(usize) -> Option<&'a SelectableLine>,
) -> Option<TextSelection> {
    let has_text = |i| line(i).is_some_and(|s| UnicodeWidthStr::width(s.text.as_str()) > 0);
    let wrapped = |i| {
        line(i).is_some_and(|s| {
            UnicodeWidthStr::width(s.text.as_str()) > 0
                && matches!(s.joiner, SelectionJoiner::Empty | SelectionJoiner::Space)
        })
    };
    let mut first = point.line;
    while first > rows.start && wrapped(first) && has_text(first - 1) {
        first -= 1;
    }
    let mut last = point.line;
    while last + 1 < rows.end && wrapped(last + 1) {
        last += 1;
    }
    if count == 3 {
        return Some(TextSelection {
            anchor: point_for_column(line(first)?, first, 0, false)?,
            head: point_for_column(line(last)?, last, usize::MAX, false)?,
        });
    }

    let mut text = String::new();
    let mut offsets = Vec::new();
    for i in first..=last {
        let row = line(i)?;
        if i > first {
            text.push_str(row.joiner.text());
        }
        offsets.push(text.len());
        text.push_str(&row.text);
    }
    let row = line(point.line)?;
    let single = TextSelection {
        anchor: point,
        head: point,
    };
    let (bytes, _) = selected_segments(single, point.line, row, &[]).next()?;
    let word = word_at(&text, offsets[point.line - first] + bytes.start)?;
    let point_at = |index: usize, local: usize| {
        let row = line(first + index)?;
        let (start, _) = row
            .text
            .grapheme_indices(true)
            .take_while(|(i, _)| *i <= local)
            .last()?;
        Some(TextPoint {
            line: first + index,
            column: row.display_start + UnicodeWidthStr::width(&row.text[..start]),
        })
    };
    let start_at = |byte: usize| {
        let index = offsets
            .partition_point(|&offset| offset <= byte)
            .checked_sub(1)?;
        let row = line(first + index)?;
        let local = byte - offsets[index];
        if local >= row.text.len() {
            point_at(index + 1, 0)
        } else {
            point_at(index, local)
        }
    };
    let end_at = |byte: usize| {
        let index = offsets
            .partition_point(|&offset| offset <= byte)
            .checked_sub(1)?;
        let row = line(first + index)?;
        let local = (byte - offsets[index]).min(row.text.len().checked_sub(1)?);
        point_at(index, local)
    };
    Some(TextSelection {
        anchor: start_at(word.start)?,
        head: end_at(word.end.checked_sub(1)?)?,
    })
}

pub(crate) fn selected_cell_range(
    selection: TextSelection,
    line: usize,
    selectable: &SelectableLine,
) -> Option<Range<usize>> {
    selected_segments(selection, line, selectable, &[])
        .next()
        .map(|(_, cells)| cells)
}

/// Pair copyable UTF-8 slices with their screen columns in one grapheme walk.
/// Display-only decorations split a row into separate selection runs.
pub(crate) fn selected_segments<'a>(
    selection: TextSelection,
    line: usize,
    selectable: &'a SelectableLine,
    omitted: &'a [Range<usize>],
) -> impl Iterator<Item = (Range<usize>, Range<usize>)> + 'a {
    let (start, end) = selection.ordered();
    let from = if line == start.line { start.column } else { 0 };
    let through = if line == end.line {
        end.column
    } else {
        usize::MAX
    };
    let mut glyphs = selectable.text.grapheme_indices(true);
    let mut column = selectable.display_start;
    let mut skips = omitted.iter().peekable();
    std::iter::from_fn(move || {
        if line < start.line || line > end.line || column > through {
            return None;
        }
        let mut first = None;
        let mut last = None;
        for (byte, glyph) in glyphs.by_ref() {
            let left = column;
            if left > through {
                break;
            }
            column = column.saturating_add(UnicodeWidthStr::width(glyph));
            if column <= from || column == left {
                continue;
            }
            while skips.peek().is_some_and(|range| range.end <= byte) {
                skips.next();
            }
            let byte_end = byte + glyph.len();
            if skips.peek().is_some_and(|range| range.start < byte_end) {
                if first.is_some() {
                    break;
                }
                continue;
            }
            first.get_or_insert((byte, left));
            last = Some((byte_end, column));
        }
        let (byte_start, cell_start) = first?;
        let (byte_end, cell_end) = last?;
        Some((byte_start..byte_end, cell_start..cell_end))
    })
}

#[cfg(test)]
pub(crate) fn selected_text<F>(selection: TextSelection, line_text: F) -> Option<String>
where
    F: FnMut(usize) -> Option<SelectableLine>,
{
    selected_text_with_omissions(selection, line_text, |_| Vec::new())
}

/// Resolve screen cells to graphemes before removing display-only byte ranges.
pub(crate) fn selected_text_with_omissions<F, G>(
    selection: TextSelection,
    line_text: F,
    omit: G,
) -> Option<String>
where
    F: FnMut(usize) -> Option<SelectableLine>,
    G: FnMut(usize) -> Vec<Range<usize>>,
{
    selected_text_mapped(selection, line_text, omit, |out, _, _, text| {
        out.push_str(text)
    })
}

/// Write each selected run after resolving display cells and removing decorations.
pub(crate) fn selected_text_mapped(
    selection: TextSelection,
    mut line_text: impl FnMut(usize) -> Option<SelectableLine>,
    mut omit: impl FnMut(usize) -> Vec<Range<usize>>,
    mut append: impl FnMut(&mut String, usize, usize, &str),
) -> Option<String> {
    let (start, end) = selection.ordered();
    let mut selected = String::new();
    let mut found = false;
    for line in start.line..=end.line {
        let Some(selectable) = line_text(line) else {
            continue;
        };
        let width = UnicodeWidthStr::width(selectable.text.as_str());
        if width == 0 {
            if found && line < end.line {
                selected.push_str(selectable.joiner.text());
            }
            continue;
        }
        let mut joiner = if found { selectable.joiner.text() } else { "" };
        for (bytes, _) in selected_segments(selection, line, &selectable, &omit(line)) {
            selected.push_str(joiner);
            append(&mut selected, line, bytes.start, &selectable.text[bytes]);
            joiner = "";
            found = true;
        }
    }
    found.then_some(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::terminal_output::{TerminalLimits, TerminalOutput};
    use crate::tui::tool_display::ToolProfile;

    fn copy_tool_output(name: &str, raw: &str) -> String {
        let lines = visible_tool_lines(name, raw);
        let Some(last) = lines.iter().rposition(|line| !line.text.is_empty()) else {
            return String::new();
        };
        let last_width = UnicodeWidthStr::width(lines[last].text.as_str());
        let selection = TextSelection {
            anchor: TextPoint { line: 0, column: 0 },
            head: TextPoint {
                line: last,
                column: last_width.saturating_sub(1),
            },
        };
        selected_text(selection, |line| lines.get(line).cloned()).unwrap_or_default()
    }

    fn visible_tool_lines(name: &str, raw: &str) -> Vec<SelectableLine> {
        match ToolProfile::for_name(name) {
            ToolProfile::Execute | ToolProfile::Task => {
                let parsed = TerminalOutput::parse(raw, TerminalLimits::test());
                let plain = parsed.plain_text();
                parsed
                    .styled_lines()
                    .into_iter()
                    .map(|spans| {
                        let mut text = String::new();
                        for span in spans {
                            if let Some(range) = span.source_range {
                                let start = range.start as usize;
                                let end = range.end as usize;
                                if start <= end && end <= plain.len() {
                                    text.push_str(&plain[start..end]);
                                    continue;
                                }
                            }
                            text.push_str(&span.text);
                        }
                        SelectableLine {
                            text,
                            display_start: 0,
                            joiner: SelectionJoiner::Newline,
                        }
                    })
                    .collect()
            }
            _ => raw
                .split('\n')
                .map(|text| SelectableLine {
                    text: text.to_string(),
                    display_start: 0,
                    joiner: SelectionJoiner::Newline,
                })
                .collect(),
        }
    }

    #[test]
    fn wide_grapheme_columns_copy_whole_characters() {
        let line = SelectableLine {
            text: "你好 world".into(),
            display_start: 0,
            joiner: SelectionJoiner::Boundary,
        };
        let selection = TextSelection {
            anchor: TextPoint { line: 0, column: 0 },
            head: TextPoint { line: 0, column: 3 },
        };

        assert_eq!(selected_cell_range(selection, 0, &line), Some(0..4));
        assert_eq!(
            selected_text(selection, |_| Some(line.clone())).as_deref(),
            Some("你好")
        );
    }

    #[test]
    fn reverse_cross_line_selection_keeps_visual_line_breaks() {
        let selection = TextSelection {
            anchor: TextPoint { line: 1, column: 3 },
            head: TextPoint { line: 0, column: 2 },
        };
        let lines = ["alpha", "第二行"];

        assert_eq!(
            selected_text(selection, |line| lines.get(line).map(|text| {
                SelectableLine {
                    text: (*text).to_string(),
                    display_start: 0,
                    joiner: SelectionJoiner::Newline,
                }
            }))
            .as_deref(),
            Some("pha\n第二")
        );
    }

    #[test]
    fn copying_ansi_progress_uses_visible_text() {
        let copied = copy_tool_output("bash", "\x1b[31mred\x1b[0m\n10%\r20%\n");
        assert!(!copied.contains('\u{1b}'));
        assert!(copied.contains("red"));
        assert!(copied.contains("20%"));
        assert!(!copied.contains("10%"));
    }

    #[test]
    fn click_selection_space_joiner_leading_space_does_not_steal_previous_line_char() {
        let lines = [
            SelectableLine {
                text: "hello".into(),
                display_start: 0,
                joiner: SelectionJoiner::Boundary,
            },
            SelectableLine {
                text: " world".into(),
                display_start: 0,
                joiner: SelectionJoiner::Space,
            },
        ];
        let sel = click_selection(TextPoint { line: 1, column: 0 }, 2, 0..2, |i| lines.get(i))
            .expect("selection");
        assert_eq!(
            sel,
            TextSelection {
                anchor: TextPoint { line: 1, column: 0 },
                head: TextPoint { line: 1, column: 0 },
            }
        );
        assert_eq!(
            selected_text(sel, |i| lines.get(i).cloned()).as_deref(),
            Some(" ")
        );
    }

    #[test]
    fn drag_hit_with_offscreen_origin_shrinks_over_blank_edge_row() {
        let lines = [
            SelectableLine {
                text: "top".into(),
                display_start: 0,
                joiner: SelectionJoiner::Boundary,
            },
            SelectableLine {
                text: String::new(),
                display_start: 0,
                joiner: SelectionJoiner::Newline,
            },
            SelectableLine {
                text: "mid".into(),
                display_start: 0,
                joiner: SelectionJoiner::Newline,
            },
            SelectableLine {
                text: String::new(),
                display_start: 0,
                joiner: SelectionJoiner::Newline,
            },
            SelectableLine {
                text: "bot".into(),
                display_start: 0,
                joiner: SelectionJoiner::Newline,
            },
        ];
        let above_origin = TextHit {
            point: TextPoint { line: 0, column: 1 },
            edge: Edge::Cell,
        };
        assert_eq!(
            drag_hit(1..4, 1, 0, Some(above_origin), |i| lines.get(i)),
            Some(TextHit {
                point: TextPoint { line: 0, column: 2 },
                edge: Edge::After,
            })
        );
        let below_origin = TextHit {
            point: TextPoint { line: 4, column: 1 },
            edge: Edge::Cell,
        };
        assert_eq!(
            drag_hit(1..4, 3, 0, Some(below_origin), |i| lines.get(i)),
            Some(TextHit {
                point: TextPoint { line: 4, column: 0 },
                edge: Edge::Before,
            })
        );
    }
}
