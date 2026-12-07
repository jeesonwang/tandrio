use tools::{ListDisplay, ListRow, ToolDisplayData};

use super::render_generic;
use crate::tui::text_selection::SelectionJoiner;
use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
use crate::tui::{MdSpan, SpanStyle};

pub(crate) fn render(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    match ctx.display {
        Some(ToolDisplayData::List(display)) => render_display(display),
        _ => {
            let mut lines = render_generic(ctx);
            if !lines.is_empty() {
                lines.insert(0, spacer_line());
            }
            lines
        }
    }
}

fn render_display(display: &ListDisplay) -> Vec<ToolLogicalLine> {
    let root = if display.root.ends_with(['/', '\\']) {
        display.root.clone()
    } else {
        format!("{}/", display.root)
    };
    let mut lines = vec![spacer_line(), entry_line(0, &root)];
    for row in &display.rows {
        lines.extend(render_row(row));
    }
    lines
}

fn render_row(row: &ListRow) -> Vec<ToolLogicalLine> {
    match row {
        ListRow::Directory { path, depth } | ListRow::File { path, depth } => {
            vec![entry_line(*depth, path)]
        }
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

fn spacer_line() -> ToolLogicalLine {
    ToolLogicalLine {
        spans: Vec::new(),
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn entry_line(depth: usize, path: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![plain(&indent(depth)), plain("- "), plain(path)],
        joiner: SelectionJoiner::Newline,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn indented_aux(depth: usize, text: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![plain(&indent(depth)), plain(text)],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn aux_line(text: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![plain(text)],
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth)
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
    use tools::{ListDisplay, ListRow, ToolDisplayData};

    use super::super::render;
    use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
    use crate::tui::SpanRole;

    fn render_list(display: &ListDisplay) -> Vec<ToolLogicalLine> {
        let data = ToolDisplayData::List(display.clone());
        render(RenderToolContext {
            name: "list_dir",
            display: Some(&data),
            output: "",
            output_base_offset: 0,
            output_truncated: false,
            cwd: None,
        })
    }

    #[test]
    fn list_body_starts_with_root_and_keeps_child_depth() {
        let display = ListDisplay {
            root: "crates/tandrio/src/tui/tool_renderers".into(),
            rows: vec![
                ListRow::File {
                    path: "edit.rs".into(),
                    depth: 1,
                },
                ListRow::File {
                    path: "list.rs".into(),
                    depth: 1,
                },
            ],
            entry_count: 9,
            truncated: false,
        };
        let lines = render_list(&display);
        assert!(lines[0].spans.is_empty(), "title and tree have a blank row");
        let text = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.starts_with("\n- crates/tandrio/src/tui/tool_renderers/\n  - edit.rs"),
            "list body starts with the complete root and indents children: {text}"
        );
        assert!(
            !text.contains("entries"),
            "list body must not repeat the header count: {text}"
        );
        assert!(text.contains("- edit.rs"), "{text}");
    }

    #[test]
    fn empty_list_still_shows_root_without_duplicate_separator() {
        let display = ListDisplay {
            root: "/Users/wjs/work/".into(),
            rows: Vec::new(),
            entry_count: 0,
            truncated: false,
        };
        let lines = render_list(&display);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].spans.is_empty());
        let root = lines[1]
            .spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>();
        assert_eq!(root, "- /Users/wjs/work/");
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
                    span.style.role == SpanRole::Plain && span.text.contains("12 files")
                })
        }));
        assert!(lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.style.role == SpanRole::Plain && span.text.contains("tui/"))
        }));
        assert!(lines.iter().any(|line| {
            !line.auxiliary
                && line.spans.iter().any(|span| {
                    span.style.role == SpanRole::Plain
                        && span.text.contains("too large to list fully")
                })
        }));
        assert!(lines.iter().flat_map(|line| &line.spans).all(|span| {
            span.style.role == SpanRole::Plain && span.style.fg.is_none() && !span.style.bold
        }));
    }
}
