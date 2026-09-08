use std::path::Path;

use nanobuild_tools::{ReadDisplay, ToolDisplayData};

use super::render_generic;
use crate::tui::syntax_highlight::highlight_file_lines;
use crate::tui::text_selection::SelectionJoiner;
use crate::tui::tool_display::{RenderToolContext, RenderToolMember, ToolLogicalLine};
use crate::tui::{MdSpan, SpanRole, SpanStyle};

pub(crate) fn render(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    if ctx.name == "read_file_group" {
        if let Some(lines) = render_members(ctx.members) {
            return lines;
        }
    }
    match ctx.display {
        Some(ToolDisplayData::Read(display)) => render_display(display),
        _ => render_generic(ctx),
    }
}

fn render_members(members: &[RenderToolMember<'_>]) -> Option<Vec<ToolLogicalLine>> {
    let mut lines = Vec::new();
    let mut rendered = false;
    for member in members {
        let Some(ToolDisplayData::Read(display)) = member.display else {
            continue;
        };
        if rendered {
            lines.push(group_separator());
        }
        lines.extend(render_member_display(display));
        rendered = true;
    }
    rendered.then_some(lines)
}

fn render_display(display: &ReadDisplay) -> Vec<ToolLogicalLine> {
    let mut lines = Vec::new();
    let rows = content_rows(display);
    let highlighted_rows = highlight_file_lines(Path::new(&display.path), &rows);
    let width = gutter_width(display);
    let hanging = width + 2;
    for (index, (text, highlighted)) in rows.iter().zip(highlighted_rows).enumerate() {
        lines.push(code_line(
            display.start_line + index,
            text,
            highlighted,
            width,
            hanging,
        ));
    }
    if display.truncated {
        lines.push(marker_line("… truncated"));
    }
    lines
}

fn render_member_display(display: &ReadDisplay) -> Vec<ToolLogicalLine> {
    let mut lines = vec![path_line(display)];
    lines.extend(render_display(display));
    lines
}

pub(crate) fn path_line(display: &ReadDisplay) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![
            styled(&display.path, SpanRole::ToolPath),
            plain("  "),
            styled(&range_text(display), SpanRole::ToolAuxiliary),
        ],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

pub(crate) fn range_text(display: &ReadDisplay) -> String {
    let count = content_rows(display).len();
    if count == 0 {
        format!("(0 of {})", display.total_lines)
    } else {
        let end = display.start_line.saturating_add(count - 1);
        format!(
            "({}-{} of {})",
            display.start_line, end, display.total_lines
        )
    }
}

// `str::lines()` drops a trailing empty row left by `join("\n")`.
fn content_rows(display: &ReadDisplay) -> Vec<&str> {
    if display.content.is_empty() {
        if display.start_line > 0 && display.total_lines > 0 {
            vec![""]
        } else {
            Vec::new()
        }
    } else {
        display.content.split('\n').collect()
    }
}

fn code_line(
    number: usize,
    text: &str,
    mut content: Vec<MdSpan>,
    width: usize,
    hanging: usize,
) -> ToolLogicalLine {
    let mut spans = vec![gutter_span(number, width), plain("  ")];
    for span in &mut content {
        span.source_range = None;
    }
    content.retain(|span| !span.text.is_empty());
    if content.is_empty() {
        content.push(plain(text));
    }
    spans.extend(content);
    ToolLogicalLine {
        spans,
        joiner: SelectionJoiner::Newline,
        auxiliary: false,
        hanging_indent: hanging,
    }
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

fn gutter_width(display: &ReadDisplay) -> usize {
    let count = content_rows(display).len();
    let last = if count == 0 {
        display.start_line
    } else {
        display.start_line.saturating_add(count - 1)
    };
    digit_width(last)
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
mod tests {
    use nanobuild_tools::{ReadDisplay, ToolDisplayData};

    use super::super::render;
    use crate::tui::tool_display::{RenderToolContext, RenderToolMember, ToolLogicalLine};
    use crate::tui::wrap::{wrap_spans_with_options, WrapOptions};
    use crate::tui::SpanRole;

    fn sample_read(path: &str, start_line: usize, content: &str) -> ReadDisplay {
        ReadDisplay {
            path: path.into(),
            start_line,
            total_lines: content.lines().count().max(1),
            content: content.into(),
            truncated: false,
        }
    }

    fn sample_read_display() -> ReadDisplay {
        sample_read("file.rs", 2, "fn very_long_function_name() {}")
    }

    fn wrap_code_lines(logical: &[ToolLogicalLine], width: usize) -> Vec<ToolLogicalLine> {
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

    fn render_read_at_width(display: &ReadDisplay, width: usize) -> Vec<ToolLogicalLine> {
        let data = ToolDisplayData::Read(display.clone());
        let logical = render(RenderToolContext {
            name: "read_file",
            display: Some(&data),
            members: &[],
            output: "",
            output_base_offset: 0,
            output_truncated: false,
            width,
            cwd: None,
        });
        wrap_code_lines(&logical, width)
    }

    fn render_grouped_reads(displays: &[ReadDisplay]) -> Vec<ToolLogicalLine> {
        let data: Vec<ToolDisplayData> = displays
            .iter()
            .cloned()
            .map(ToolDisplayData::Read)
            .collect();
        let members: Vec<RenderToolMember<'_>> = data
            .iter()
            .map(|display| RenderToolMember {
                name: "read_file",
                summary: "read_file",
                display: Some(display),
                output: "",
                output_base_offset: 0,
                output_truncated: false,
            })
            .collect();
        render(RenderToolContext {
            name: "read_file_group",
            display: None,
            members: &members,
            output: "1|should-not-render-as-code",
            output_base_offset: 0,
            output_truncated: false,
            width: 80,
            cwd: None,
        })
    }

    fn line_is_group_separator(line: &ToolLogicalLine) -> bool {
        line.spans.iter().all(|span| span.text.is_empty())
    }

    fn render_read(display: &ReadDisplay) -> Vec<ToolLogicalLine> {
        let data = ToolDisplayData::Read(display.clone());
        render(RenderToolContext {
            name: "read_file",
            display: Some(&data),
            members: &[],
            output: "",
            output_base_offset: 0,
            output_truncated: false,
            width: 80,
            cwd: None,
        })
    }

    fn line_text(line: &ToolLogicalLine) -> String {
        line.spans.iter().map(|span| span.text.as_str()).collect()
    }

    fn gutter_numbers(lines: &[ToolLogicalLine]) -> Vec<String> {
        lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .filter(|span| span.style.role == SpanRole::ToolNumber)
            .map(|span| span.text.trim().to_string())
            .collect()
    }

    #[test]
    fn read_continuation_row_keeps_gutter_width_without_repeating_number() {
        let lines = render_read_at_width(&sample_read_display(), 12);
        let first = &lines[0];
        let cont = &lines[1];
        assert!(first
            .spans
            .iter()
            .any(|span| span.text.contains("2") && span.style.role == SpanRole::ToolNumber));
        assert!(first.spans.iter().any(|span| span.text == "  "));
        assert_eq!(cont.hanging_indent, first.hanging_indent);
        assert!(!cont
            .spans
            .iter()
            .any(|span| span.style.role == SpanRole::ToolNumber && span.text.contains("2")));
    }

    #[test]
    fn read_highlight_preserves_multiline_comment_state() {
        let display = sample_read("file.rs", 1, "/* open\ninside\n*/");
        let lines = super::render_display(&display);
        let comment_style = lines[0]
            .spans
            .iter()
            .find(|span| span.text.contains("open"))
            .expect("opening comment span")
            .style;
        let inside_style = lines[1]
            .spans
            .iter()
            .find(|span| span.text.contains("inside"))
            .expect("continued comment span")
            .style;

        assert_eq!(inside_style, comment_style);
    }

    #[test]
    fn grouped_read_renders_each_member_display_with_separator() {
        let lines = render_grouped_reads(&[
            sample_read("a.rs", 1, "fn a() {}"),
            sample_read("b.rs", 1, "fn b() {}"),
        ]);
        assert!(lines
            .iter()
            .any(|line| line.spans.iter().any(|span| span.text.contains("a.rs"))));
        assert!(lines
            .iter()
            .any(|line| line.spans.iter().any(|span| span.text.contains("b.rs"))));
        assert!(lines
            .iter()
            .any(|line| line.auxiliary && line.spans.is_empty() || line_is_group_separator(line)));
    }

    #[test]
    fn read_trailing_blank_line_keeps_last_empty_row_and_range_end() {
        let display = ReadDisplay {
            path: "file.rs".into(),
            start_line: 1,
            total_lines: 2,
            content: "fn x() {}\n".into(),
            truncated: false,
        };
        let lines = render_read(&display);
        assert!(
            !line_text(&lines[0]).contains("file.rs"),
            "single-file body must not repeat the path: {}",
            line_text(&lines[0])
        );
        assert_eq!(gutter_numbers(&lines), ["1", "2"]);
        assert_eq!(line_text(&lines[0]), "1  fn x() {}");
        assert_eq!(line_text(&lines[1]).trim(), "2");
    }

    #[test]
    fn read_single_empty_line_is_not_an_empty_slice() {
        let blank = ReadDisplay {
            path: "file.rs".into(),
            start_line: 4,
            total_lines: 10,
            content: String::new(),
            truncated: false,
        };
        let blank_lines = render_read(&blank);
        assert_eq!(line_text(&blank_lines[0]).trim(), "4");
        assert_eq!(gutter_numbers(&blank_lines), ["4"]);

        let empty = ReadDisplay {
            path: "file.rs".into(),
            start_line: 0,
            total_lines: 10,
            content: String::new(),
            truncated: false,
        };
        let empty_lines = render_read(&empty);
        assert!(empty_lines.is_empty(), "{}", line_text(&empty_lines[0]));
        assert!(gutter_numbers(&empty_lines).is_empty());
    }

    #[test]
    fn read_offset_past_eof_renders_empty_slice() {
        let display = ReadDisplay {
            path: "file.rs".into(),
            start_line: 0,
            total_lines: 3,
            content: String::new(),
            truncated: false,
        };
        let lines = render_read(&display);
        assert!(
            lines.is_empty(),
            "empty slices have no body rows: {:?}",
            lines.iter().map(line_text).collect::<Vec<_>>()
        );
        assert!(gutter_numbers(&lines).is_empty());
    }

    #[test]
    fn read_last_empty_line_keeps_range_and_gutter() {
        let display = ReadDisplay {
            path: "file.rs".into(),
            start_line: 3,
            total_lines: 3,
            content: String::new(),
            truncated: false,
        };
        let lines = render_read(&display);
        assert_eq!(gutter_numbers(&lines), ["3"]);
        assert_eq!(line_text(&lines[0]).trim(), "3");
    }
}
