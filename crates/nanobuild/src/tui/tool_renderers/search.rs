use nanobuild_tools::{SearchDisplay, SearchLine, SearchLineKind, ToolDisplayData};

use super::render_generic;
use crate::tui::text_selection::SelectionJoiner;
use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
use crate::tui::{MdSpan, SpanRole, SpanStyle};

pub(crate) fn render(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    match ctx.display {
        Some(ToolDisplayData::Search(display)) => render_display(display),
        _ => render_generic(ctx),
    }
}

fn render_display(display: &SearchDisplay) -> Vec<ToolLogicalLine> {
    let mut lines = vec![details_line(display)];
    let width = gutter_width(display);
    let hanging = width + 1;
    for (index, group) in display.groups.iter().enumerate() {
        if index > 0 {
            lines.push(group_separator());
        }
        lines.push(path_line(&group.path));
        for line in &group.lines {
            lines.push(hit_line(line, width, hanging));
        }
    }
    if display.truncated {
        lines.push(marker_line("… truncated"));
    }
    lines
}

fn details_line(display: &SearchDisplay) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![
            styled(&display.pattern, SpanRole::ToolAuxiliary),
            plain("  "),
            styled(&display.scope, SpanRole::ToolPath),
        ],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn path_line(path: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![styled(path, SpanRole::ToolPath)],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn hit_line(line: &SearchLine, width: usize, hanging: usize) -> ToolLogicalLine {
    let mut spans = vec![gutter_span(line.line_number, width), plain(" ")];
    if line.kind == SearchLineKind::Match {
        spans.extend(emphasize_matches(&line.text, &line.matched_ranges));
    } else {
        spans.push(plain(&line.text));
    }
    ToolLogicalLine {
        spans,
        joiner: SelectionJoiner::Newline,
        auxiliary: false,
        hanging_indent: hanging,
    }
}

fn emphasize_matches(text: &str, ranges: &[std::ops::Range<usize>]) -> Vec<MdSpan> {
    let mut spans = Vec::new();
    let mut cursor = 0;
    for range in ranges {
        let start = range.start.min(text.len());
        let end = range.end.min(text.len());
        if start < cursor || start >= end {
            continue;
        }
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        if start > cursor {
            spans.push(plain(&text[cursor..start]));
        }
        spans.push(styled(&text[start..end], SpanRole::ToolMatch));
        cursor = end;
    }
    if cursor < text.len() {
        spans.push(plain(&text[cursor..]));
    }
    if spans.is_empty() {
        spans.push(plain(text));
    }
    spans
}

fn group_separator() -> ToolLogicalLine {
    ToolLogicalLine {
        spans: Vec::new(),
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn marker_line(text: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![styled(text, SpanRole::ToolAuxiliary)],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn gutter_width(display: &SearchDisplay) -> usize {
    display
        .groups
        .iter()
        .flat_map(|group| group.lines.iter())
        .map(|line| line.line_number)
        .max()
        .map(digit_width)
        .unwrap_or(1)
}

fn digit_width(n: usize) -> usize {
    n.max(1).to_string().len()
}

fn gutter_span(number: usize, width: usize) -> MdSpan {
    MdSpan {
        text: format!("{number:>width$}"),
        style: SpanStyle {
            role: SpanRole::ToolNumber,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn styled(text: &str, role: SpanRole) -> MdSpan {
    MdSpan {
        text: text.to_string(),
        style: SpanStyle {
            role,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn plain(text: &str) -> MdSpan {
    MdSpan {
        text: text.to_string(),
        style: SpanStyle::default(),
        source_range: None,
    }
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use nanobuild_tools::{
        SearchDisplay, SearchGroup, SearchLine, SearchLineKind, ToolDisplayData,
    };

    use super::super::render;
    use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
    use crate::tui::wrap::{wrap_spans_with_options, WrapOptions};
    use crate::tui::SpanRole;

    fn sample_search_display() -> SearchDisplay {
        SearchDisplay {
            pattern: "needle".into(),
            scope: ".".into(),
            groups: vec![SearchGroup {
                path: "foo.rs".into(),
                lines: vec![
                    SearchLine {
                        line_number: 2,
                        kind: SearchLineKind::Context,
                        text: "context before".into(),
                        matched_ranges: Vec::new(),
                    },
                    SearchLine {
                        line_number: 3,
                        kind: SearchLineKind::Match,
                        text: "hello needle world".into(),
                        matched_ranges: vec![6..12],
                    },
                ],
            }],
            truncated: false,
        }
    }

    fn render_search(display: &SearchDisplay) -> Vec<ToolLogicalLine> {
        let data = ToolDisplayData::Search(display.clone());
        render(RenderToolContext {
            name: "grep",
            display: Some(&data),
            members: &[],
            output: "",
            output_base_offset: 0,
            output_truncated: false,
            width: 80,
            cwd: None,
        })
    }

    fn wrap_hit_lines(logical: &[ToolLogicalLine], width: usize) -> Vec<ToolLogicalLine> {
        let mut rows = Vec::new();
        for line in logical {
            if line.hanging_indent == 0 {
                continue;
            }
            let wrapped = wrap_spans_with_options(
                &line.spans,
                WrapOptions {
                    width,
                    hanging_indent: line.hanging_indent,
                },
            );
            for row in wrapped {
                rows.push(ToolLogicalLine {
                    spans: row.spans,
                    joiner: row.joiner,
                    auxiliary: line.auxiliary,
                    hanging_indent: line.hanging_indent,
                });
            }
        }
        rows
    }

    #[test]
    fn search_date_prefixed_heading_keeps_path_not_year_number() {
        let display = SearchDisplay {
            pattern: "needle".into(),
            scope: ".".into(),
            groups: vec![SearchGroup {
                path: "2026-09-03-note.md".into(),
                lines: vec![SearchLine {
                    line_number: 12,
                    kind: SearchLineKind::Match,
                    text: "needle".into(),
                    matched_ranges: vec![0..6],
                }],
            }],
            truncated: false,
        };
        let lines = render_search(&display);
        assert!(
            lines.iter().any(|line| {
                line.spans.iter().any(|span| {
                    span.text.contains("2026-09-03-note.md")
                        && span.style.role == SpanRole::ToolPath
                })
            }),
            "date-prefixed heading should render as a path"
        );
        assert!(
            !lines.iter().any(|line| {
                line.spans.iter().any(|span| {
                    span.style.role == SpanRole::ToolNumber && span.text.contains("2026")
                })
            }),
            "year prefix must not be a ToolNumber"
        );
    }

    #[test]
    fn search_emphasizes_only_matched_ranges() {
        let lines = render_search(&sample_search_display());
        assert!(lines.iter().any(|line| line
            .spans
            .iter()
            .any(|span| span.style.role == SpanRole::ToolPath)));
        assert!(lines.iter().any(|line| line
            .spans
            .iter()
            .any(|span| span.style.role == SpanRole::ToolNumber)));
        assert!(lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.style.role == SpanRole::ToolMatch && span.text == "needle")
        }));
        assert!(lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.text.contains("context") && span.style.role != SpanRole::ToolMatch)
        }));
    }

    #[test]
    fn search_continuation_row_keeps_gutter_width_without_repeating_number() {
        let display = SearchDisplay {
            pattern: "needle".into(),
            scope: ".".into(),
            groups: vec![SearchGroup {
                path: "very/long/path/to/file.rs".into(),
                lines: vec![SearchLine {
                    line_number: 12,
                    kind: SearchLineKind::Match,
                    text: "this_is_a_very_long_match_line_with_needle_inside".into(),
                    matched_ranges: vec![31..37],
                }],
            }],
            truncated: false,
        };
        let data = ToolDisplayData::Search(display.clone());
        let logical = render(RenderToolContext {
            name: "grep",
            display: Some(&data),
            members: &[],
            output: "",
            output_base_offset: 0,
            output_truncated: false,
            width: 12,
            cwd: None,
        });
        let lines = wrap_hit_lines(&logical, 12);
        let first = &lines[0];
        let cont = &lines[1];
        assert!(first
            .spans
            .iter()
            .any(|span| span.text.contains("12") && span.style.role == SpanRole::ToolNumber));
        assert_eq!(cont.hanging_indent, first.hanging_indent);
        assert!(!cont
            .spans
            .iter()
            .any(|span| span.style.role == SpanRole::ToolNumber && span.text.contains("12")));
    }
}
