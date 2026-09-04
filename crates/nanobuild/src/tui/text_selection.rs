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

    pub(crate) fn is_empty(self) -> bool {
        self.anchor == self.head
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

pub(crate) fn selected_cell_range(
    selection: TextSelection,
    line: usize,
    selectable: &SelectableLine,
) -> Option<Range<usize>> {
    let (start, end) = selection.ordered();
    if line < start.line || line > end.line {
        return None;
    }
    let width = UnicodeWidthStr::width(selectable.text.as_str());
    if width == 0 {
        return None;
    }
    let from = if line == start.line {
        start.column.saturating_sub(selectable.display_start)
    } else {
        0
    };
    let through = if line == end.line {
        end.column.saturating_sub(selectable.display_start)
    } else {
        width.saturating_sub(1)
    };
    grapheme_selection(&selectable.text, from, through).map(|(_, _, cells)| {
        cells.start.saturating_add(selectable.display_start)
            ..cells.end.saturating_add(selectable.display_start)
    })
}

pub(crate) fn selected_text<F>(selection: TextSelection, mut line_text: F) -> Option<String>
where
    F: FnMut(usize) -> Option<SelectableLine>,
{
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
        let from = if line == start.line {
            start.column.saturating_sub(selectable.display_start)
        } else {
            0
        };
        let through = if line == end.line {
            end.column.saturating_sub(selectable.display_start)
        } else {
            width.saturating_sub(1)
        };
        let (byte_start, byte_end, _) = grapheme_selection(&selectable.text, from, through)?;
        if found {
            selected.push_str(selectable.joiner.text());
        }
        selected.push_str(&selectable.text[byte_start..byte_end]);
        found = true;
    }
    found.then_some(selected)
}

fn grapheme_selection(
    text: &str,
    from: usize,
    through: usize,
) -> Option<(usize, usize, Range<usize>)> {
    if from > through {
        return None;
    }
    let mut display_col = 0usize;
    let mut first = None;
    let mut last = None;
    for (byte_start, grapheme) in text.grapheme_indices(true) {
        let width = UnicodeWidthStr::width(grapheme);
        let display_end = display_col.saturating_add(width);
        if width > 0 && display_end > from && display_col <= through {
            first.get_or_insert((byte_start, display_col));
            last = Some((byte_start + grapheme.len(), display_end));
        }
        display_col = display_end;
    }
    let ((byte_start, cell_start), (byte_end, cell_end)) = (first?, last?);
    Some((byte_start, byte_end, cell_start..cell_end))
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
        assert_eq!(copied.contains('\u{1b}'), false);
        assert!(copied.contains("red"));
        assert!(copied.contains("20%"));
        assert!(!copied.contains("10%"));
    }
}
