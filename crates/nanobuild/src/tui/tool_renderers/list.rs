use nanobuild_tools::{ListDisplay, ListRow, ToolDisplayData};

use super::render_generic;
use crate::tui::text_selection::SelectionJoiner;
use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
use crate::tui::{MdSpan, SpanRole, SpanStyle};

pub(crate) fn render(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    match ctx.display {
        Some(ToolDisplayData::List(display)) => render_display(display),
        _ => render_generic(ctx),
    }
}

fn render_display(display: &ListDisplay) -> Vec<ToolLogicalLine> {
    let mut lines = vec![details_line(display)];
    for row in &display.rows {
        lines.extend(render_row(row));
    }
    lines
}

fn details_line(display: &ListDisplay) -> ToolLogicalLine {
    let noun = if display.entry_count == 1 {
        "entry"
    } else {
        "entries"
    };
    let count = if display.truncated {
        format!("({} {noun}, truncated)", display.entry_count)
    } else {
        format!("({} {noun})", display.entry_count)
    };
    ToolLogicalLine {
        spans: vec![
            styled(&display.root, SpanRole::ToolPath),
            plain("  "),
            styled(&count, SpanRole::ToolAuxiliary),
        ],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn render_row(row: &ListRow) -> Vec<ToolLogicalLine> {
    match row {
        ListRow::Directory { path, depth } => {
            vec![entry_line(*depth, path, SpanRole::ToolPath)]
        }
        ListRow::File { path, depth } => vec![entry_line(*depth, path, SpanRole::Plain)],
        ListRow::Summary { depth, text } => {
            vec![indented_aux(*depth, text)]
        }
        ListRow::Notice { text } => text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| aux_line(line.trim()))
            .collect(),
    }
}

fn entry_line(depth: usize, path: &str, role: SpanRole) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![plain(&indent(depth)), plain("- "), styled(path, role)],
        joiner: SelectionJoiner::Newline,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn indented_aux(depth: usize, text: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![plain(&indent(depth)), styled(text, SpanRole::ToolAuxiliary)],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn aux_line(text: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![styled(text, SpanRole::ToolAuxiliary)],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth)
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
    use nanobuild_tools::{ListDisplay, ListRow, ToolDisplayData};

    use super::super::render;
    use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
    use crate::tui::SpanRole;

    fn render_list(display: &ListDisplay) -> Vec<ToolLogicalLine> {
        let data = ToolDisplayData::List(display.clone());
        render(RenderToolContext {
            name: "list_dir",
            display: Some(&data),
            members: &[],
            output: "",
            output_base_offset: 0,
            output_truncated: false,
            width: 80,
            cwd: None,
        })
    }

    #[test]
    fn list_renderer_distinguishes_summary_and_file_rows() {
        let display = ListDisplay {
            root: "src".into(),
            rows: vec![
                ListRow::Directory {
                    path: "tui/".into(),
                    depth: 1,
                },
                ListRow::Summary {
                    depth: 2,
                    text: "12 files (rs, toml)".into(),
                },
                ListRow::Notice {
                    text: "too large to list fully".into(),
                },
            ],
            entry_count: 12,
            truncated: true,
        };
        let lines = render_list(&display);
        assert!(lines
            .iter()
            .any(|line| line.spans.iter().any(|span| span.text.contains("tui/"))));
        assert!(lines.iter().any(|line| {
            !line.auxiliary
                && line.spans.iter().any(|span| {
                    span.style.role == SpanRole::ToolAuxiliary && span.text.contains("12 files")
                })
        }));
        assert!(lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.style.role == SpanRole::ToolPath && span.text.contains("tui/"))
        }));
        assert!(lines.iter().any(|line| {
            !line.auxiliary
                && line.spans.iter().any(|span| {
                    span.style.role == SpanRole::ToolAuxiliary
                        && span.text.contains("too large to list fully")
                })
        }));
    }
}
