use std::path::Path;

use nanobuild_tools::{DiffHunk, DiffLine, DiffLineKind, EditDisplay, EditKind, ToolDisplayData};

use super::render_generic;
use crate::tui::syntax_highlight::highlight_file_lines;
use crate::tui::text_selection::SelectionJoiner;
use crate::tui::theme::{DIFF_DELETE, DIFF_DELETE_BG, DIFF_INSERT, DIFF_INSERT_BG};
use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine};
use crate::tui::{MdSpan, SpanRole, SpanStyle, TerminalColor};

pub(crate) fn render(ctx: RenderToolContext<'_>) -> Vec<ToolLogicalLine> {
    match ctx.display {
        Some(ToolDisplayData::Edit(display)) => {
            let mut lines = reason_lines(ctx.output, !display.hunks.is_empty());
            if display.hunks.is_empty() && display.preview.is_none() {
                if lines.is_empty() {
                    return render_generic(ctx);
                }
                return lines;
            }
            lines.extend(render_display(display));
            lines
        }
        _ => render_generic(ctx),
    }
}

fn reason_lines(output: &str, has_hunks: bool) -> Vec<ToolLogicalLine> {
    if output.is_empty() || (has_hunks && looks_like_unified_diff(output)) {
        return Vec::new();
    }
    output
        .lines()
        .map(|text| ToolLogicalLine {
            spans: vec![styled(text, SpanRole::ToolAuxiliary)],
            joiner: SelectionJoiner::Newline,
            auxiliary: false,
            hanging_indent: 0,
        })
        .collect()
}

fn looks_like_unified_diff(text: &str) -> bool {
    text.starts_with("--- ") || text.contains("\n--- ")
}

fn render_display(display: &EditDisplay) -> Vec<ToolLogicalLine> {
    let mut lines = Vec::new();
    if display.hunks.is_empty() {
        if let Some(preview) = display.preview.as_deref() {
            lines.push(details_line(display));
            lines.extend(preview_lines(preview));
        }
        return lines;
    }

    let (old_width, new_width) = gutter_widths(&display.hunks);
    for (index, hunk) in display.hunks.iter().enumerate() {
        if index > 0 {
            lines.push(marker_line("…"));
        }
        if !hunk.header.is_empty() {
            lines.push(marker_line(&hunk.header));
        }
        // A diff interleaves two versions. Context advances both parsers; a
        // truncation marker starts a fresh segment because text was omitted.
        for segment in hunk
            .lines
            .split_inclusive(|line| line.kind == DiffLineKind::Hunk)
        {
            let old = segment
                .iter()
                .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Delete))
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>();
            let new = segment
                .iter()
                .filter(|l| matches!(l.kind, DiffLineKind::Context | DiffLineKind::Insert))
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>();
            let mut old_styles = highlight_file_lines(Path::new(&display.path), &old).into_iter();
            let mut new_styles = highlight_file_lines(Path::new(&display.path), &new).into_iter();
            for line in segment {
                let content = match line.kind {
                    DiffLineKind::Delete => old_styles.next(),
                    DiffLineKind::Insert => new_styles.next(),
                    DiffLineKind::Context => {
                        old_styles.next();
                        new_styles.next()
                    }
                    DiffLineKind::Hunk => None,
                }
                .unwrap_or_default();
                lines.push(hunk_line(line, content, old_width, new_width));
            }
        }
    }
    lines
}

fn details_line(display: &EditDisplay) -> ToolLogicalLine {
    let mut spans = vec![
        styled(kind_label(display.kind), SpanRole::ToolAuxiliary),
        plain("  "),
        styled(&display.path, SpanRole::ToolPath),
    ];
    if let Some(n) = display.line_count {
        spans.push(plain(&format!("  ({n} lines)")));
    }
    ToolLogicalLine {
        spans,
        joiner: SelectionJoiner::Boundary,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn preview_lines(preview: &str) -> Vec<ToolLogicalLine> {
    preview
        .lines()
        .map(|text| ToolLogicalLine {
            spans: vec![plain(text)],
            joiner: SelectionJoiner::Newline,
            auxiliary: false,
            hanging_indent: 0,
        })
        .collect()
}

fn hunk_line(
    line: &DiffLine,
    mut content: Vec<MdSpan>,
    old_width: usize,
    new_width: usize,
) -> ToolLogicalLine {
    if line.kind == DiffLineKind::Hunk {
        return marker_line(&line.text);
    }
    let hanging = old_width + 1 + new_width + 1 + 2;
    let mut spans = vec![
        gutter_span(line.old_line, old_width),
        plain(" "),
        gutter_span(line.new_line, new_width),
        plain(" "),
    ];
    let mut sign = vec![plain(match line.kind {
        DiffLineKind::Insert => "+ ",
        DiffLineKind::Delete => "- ",
        DiffLineKind::Context | DiffLineKind::Hunk => "  ",
    })];
    overlay_diff(&mut sign, line.kind);
    spans.extend(sign);
    for span in &mut content {
        span.source_range = None;
    }
    content.retain(|span| !span.text.is_empty());
    if content.is_empty() {
        content.push(plain(&line.text));
    }
    overlay_diff(&mut content, line.kind);
    spans.extend(content);
    ToolLogicalLine {
        spans,
        joiner: SelectionJoiner::Newline,
        auxiliary: false,
        hanging_indent: hanging,
    }
}

fn marker_line(text: &str) -> ToolLogicalLine {
    ToolLogicalLine {
        spans: vec![styled(text, SpanRole::ToolAuxiliary)],
        joiner: SelectionJoiner::Newline,
        auxiliary: false,
        hanging_indent: 0,
    }
}

fn gutter_widths(hunks: &[DiffHunk]) -> (usize, usize) {
    let mut old_max = 1usize;
    let mut new_max = 1usize;
    for hunk in hunks {
        for line in &hunk.lines {
            if let Some(n) = line.old_line {
                old_max = old_max.max(n);
            }
            if let Some(n) = line.new_line {
                new_max = new_max.max(n);
            }
        }
    }
    (digit_width(old_max), digit_width(new_max))
}

fn digit_width(n: usize) -> usize {
    n.to_string().len()
}

fn gutter_span(number: Option<usize>, width: usize) -> MdSpan {
    let text = match number {
        Some(n) => format!("{n:>width$}"),
        None => " ".repeat(width),
    };
    MdSpan {
        text,
        style: SpanStyle {
            role: if number.is_some() {
                SpanRole::ToolNumber
            } else {
                SpanRole::ToolAuxiliary
            },
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn overlay_diff(spans: &mut [MdSpan], kind: DiffLineKind) {
    let Some((role, fg, bg)) = diff_style(kind) else {
        return;
    };
    for span in spans {
        span.style.role = role;
        span.style.bg = Some(bg);
        // Diff semantics take precedence over syntax foregrounds (Markdown
        // lists, for example, may otherwise paint an added line red).
        span.style.fg = Some(fg);
    }
}

fn diff_style(kind: DiffLineKind) -> Option<(SpanRole, TerminalColor, TerminalColor)> {
    match kind {
        DiffLineKind::Insert => Some((
            SpanRole::ToolDiffInsert,
            rgb(DIFF_INSERT),
            rgb(DIFF_INSERT_BG),
        )),
        DiffLineKind::Delete => Some((
            SpanRole::ToolDiffDelete,
            rgb(DIFF_DELETE),
            rgb(DIFF_DELETE_BG),
        )),
        DiffLineKind::Context | DiffLineKind::Hunk => None,
    }
}

fn kind_label(kind: EditKind) -> &'static str {
    match kind {
        EditKind::Create => "Create",
        EditKind::Update => "Update",
        EditKind::Delete => "Delete",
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

fn rgb(color: (u8, u8, u8)) -> TerminalColor {
    TerminalColor::Rgb(color.0, color.1, color.2)
}

#[cfg(test)]
mod tests {
    use nanobuild_tools::{
        DiffHunk, DiffLine, DiffLineKind, EditDisplay, EditKind, ToolDisplayData,
    };

    #[test]
    fn context_highlight_keeps_multiline_comment_state() {
        let mut display = sample_update_display();
        display.path = "test.rs".into();
        display.hunks = vec![DiffHunk {
            header: String::new(),
            lines: ["/*", "value", "*/", "/* value */"]
                .into_iter()
                .map(|text| DiffLine {
                    old_line: Some(1),
                    new_line: Some(1),
                    kind: DiffLineKind::Context,
                    text: text.into(),
                })
                .collect(),
        }];
        let rows = super::render_display(&display);
        let fg = |row: &crate::tui::tool_display::ToolLogicalLine| {
            row.spans
                .iter()
                .find(|s| s.text.contains("value"))
                .unwrap()
                .style
                .fg
        };
        assert_eq!(fg(&rows[1]), fg(&rows[3]));
    }

    use super::super::render;
    use crate::tui::tool_display::{RenderToolContext, ToolLogicalLine, ToolProfile};
    use crate::tui::SpanRole;

    fn sample_update_display() -> EditDisplay {
        EditDisplay {
            path: "file.rs".into(),
            kind: EditKind::Update,
            hunks: vec![DiffHunk {
                header: "@@ -1,1 +1,1 @@".into(),
                lines: vec![
                    DiffLine {
                        old_line: Some(1),
                        new_line: None,
                        kind: DiffLineKind::Delete,
                        text: "old".into(),
                    },
                    DiffLine {
                        old_line: None,
                        new_line: Some(1),
                        kind: DiffLineKind::Insert,
                        text: "new".into(),
                    },
                ],
            }],
            additions: 1,
            deletions: 1,
            line_count: None,
            preview: None,
        }
    }

    fn render_edit(display: &EditDisplay) -> Vec<ToolLogicalLine> {
        render_edit_with_output(display, "")
    }

    fn render_edit_with_output(display: &EditDisplay, output: &str) -> Vec<ToolLogicalLine> {
        let data = ToolDisplayData::Edit(display.clone());
        render(RenderToolContext {
            name: "search_replace",
            display: Some(&data),
            members: &[],
            output,
            output_base_offset: 0,
            output_truncated: false,
            width: 80,
            cwd: None,
        })
    }

    #[test]
    fn cancelled_edit_body_leads_with_reason_then_colored_hunks() {
        let lines = render_edit_with_output(&sample_update_display(), "cancelled");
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
        assert!(text.starts_with("cancelled"), "{text}");
        assert!(lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.style.role == SpanRole::ToolDiffInsert && span.style.bg.is_some())
        }));
        assert!(!text.contains("+++ "), "{text}");
    }

    #[test]
    fn edit_hunk_has_separate_old_and_new_gutters() {
        let lines = render_edit(&sample_update_display());
        assert!(lines.iter().any(|line| {
            line.spans.iter().any(|span| span.text.contains("1")) && line.hanging_indent > 0
        }));
        assert!(lines.iter().any(|line| {
            line.spans.iter().any(|span| {
                span.style.bg.is_some()
                    && matches!(span.style.role, SpanRole::ToolDiffInsert | SpanRole::Plain)
            })
        }));
    }

    #[test]
    fn edit_hunk_header_does_not_use_diff_roles() {
        let lines = render_edit(&sample_update_display());
        let header = &lines[0];
        assert_eq!(
            header
                .spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>(),
            "@@ -1,1 +1,1 @@"
        );
        assert!(header.spans.iter().all(|span| {
            !matches!(
                span.style.role,
                SpanRole::ToolDiffInsert | SpanRole::ToolDiffDelete
            )
        }));
        assert!(lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.style.role == SpanRole::ToolDiffInsert)
        }));
        assert!(lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.style.role == SpanRole::ToolDiffDelete)
        }));
    }

    #[test]
    fn write_file_without_hunks_shows_preview_not_diff_roles() {
        let display = EditDisplay {
            path: "new.rs".into(),
            kind: EditKind::Create,
            hunks: Vec::new(),
            additions: 0,
            deletions: 0,
            line_count: Some(1),
            preview: Some("fn main() {}".into()),
        };
        let lines = render_edit(&display);
        assert!(lines.iter().all(|line| {
            line.spans.iter().all(|span| {
                !matches!(
                    span.style.role,
                    SpanRole::ToolDiffMeta
                        | SpanRole::ToolDiffHunk
                        | SpanRole::ToolDiffInsert
                        | SpanRole::ToolDiffDelete
                )
            })
        }));
        assert!(lines
            .iter()
            .any(|line| line.spans.iter().any(|span| span.text.contains("fn main"))));
    }

    #[test]
    fn bash_diff_never_uses_edit_renderer() {
        assert_eq!(ToolProfile::for_name("bash"), ToolProfile::Execute);
    }

    #[test]
    fn edit_markdown_diff_uses_semantic_colors_and_separate_signs() {
        let mut display = sample_update_display();
        display.path = "progress.md".into();
        for line in &mut display.hunks[0].lines {
            line.text = "- **item** — description".into();
        }
        let lines = render_edit(&display);
        for (role, sign, color) in [
            (SpanRole::ToolDiffInsert, "+ ", super::DIFF_INSERT),
            (SpanRole::ToolDiffDelete, "- ", super::DIFF_DELETE),
        ] {
            let row = lines
                .iter()
                .find(|line| line.spans.iter().any(|s| s.style.role == role))
                .unwrap();
            assert!(row
                .spans
                .iter()
                .any(|s| s.text == sign && s.style.role == role));
            for span in row.spans.iter().filter(|s| s.style.role == role) {
                assert_eq!(span.style.fg, Some(super::rgb(color)), "{span:?}");
            }
        }
    }
}
