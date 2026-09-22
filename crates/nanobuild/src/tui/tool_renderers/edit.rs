use std::path::Path;

use tools::{DiffHunk, DiffLine, DiffLineKind, EditDisplay, EditKind, ToolDisplayData};

use super::render_generic;
use crate::tui::syntax_highlight::highlight_file_lines;
use crate::tui::text_selection::SelectionJoiner;
use crate::tui::theme::{DIFF_DELETE_BG, DIFF_INSERT_BG};

const CONTENT_GAP: &str = "  ";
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
    if output.is_empty()
        || (has_hunks && (looks_like_unified_diff(output) || is_edit_status(output)))
    {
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

/// `updated path` is the tool's status line. The structured diff already names the file.
fn is_edit_status(text: &str) -> bool {
    let line = text.trim();
    let Some((verb, rest)) = line.split_once(' ') else {
        return false;
    };
    matches!(verb, "updated" | "created" | "deleted") && !rest.is_empty() && !line.contains('\n')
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

    for (index, hunk) in display.hunks.iter().enumerate() {
        if index > 0 {
            lines.push(gap_line(hunk_gap(&display.hunks[index - 1], hunk)));
        }
        let width = gutter_width(hunk);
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
                if line.kind == DiffLineKind::Hunk {
                    lines.push(marker_line(&line.text));
                    continue;
                }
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
                lines.push(diff_line(line, content, width));
            }
        }
    }
    lines
}

/// New-file lines omitted between two hunks. Deletes have no new-file number.
fn hunk_gap(prev: &DiffHunk, next: &DiffHunk) -> Option<usize> {
    let anchor = |line: &DiffLine| match line.kind {
        DiffLineKind::Context | DiffLineKind::Insert => line.new_line,
        DiffLineKind::Delete | DiffLineKind::Hunk => None,
    };
    let prev_last = prev.lines.iter().rev().find_map(anchor)?;
    let next_first = next.lines.iter().find_map(anchor)?;
    next_first
        .checked_sub(prev_last)
        .and_then(|distance| distance.checked_sub(1))
        .filter(|n| *n > 0)
}

fn gap_line(gap: Option<usize>) -> ToolLogicalLine {
    let text = match gap {
        Some(1) => "… 1 unchanged line".to_string(),
        Some(n) => format!("… {n} unchanged lines"),
        None => "…".to_string(),
    };
    marker_line(&text)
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

fn diff_line(line: &DiffLine, mut content: Vec<MdSpan>, width: usize) -> ToolLogicalLine {
    let hanging = width + CONTENT_GAP.len();
    let number = match line.kind {
        DiffLineKind::Delete => line.old_line,
        DiffLineKind::Insert | DiffLineKind::Context => line.new_line.or(line.old_line),
        DiffLineKind::Hunk => None,
    };
    let gutter_role = match line.kind {
        DiffLineKind::Delete => SpanRole::ToolDiffDelete,
        DiffLineKind::Insert => SpanRole::ToolDiffInsert,
        DiffLineKind::Context | DiffLineKind::Hunk => SpanRole::ToolAuxiliary,
    };
    let mut spans = vec![gutter_span(number, width, gutter_role), plain(CONTENT_GAP)];
    for span in &mut content {
        span.source_range = None;
    }
    content.retain(|span| !span.text.is_empty());
    if content.is_empty() {
        let text = if line.text.is_empty() {
            " "
        } else {
            line.text.as_str()
        };
        content.push(plain(text));
    }
    // Background carries the diff. Syntax foreground stays so a markdown
    // list marker or a keyword does not get repainted as the whole line.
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

fn gutter_width(hunk: &DiffHunk) -> usize {
    let mut max_line = 1usize;
    for line in &hunk.lines {
        if let Some(n) = line.old_line {
            max_line = max_line.max(n);
        }
        if let Some(n) = line.new_line {
            max_line = max_line.max(n);
        }
    }
    digit_width(max_line)
}

fn digit_width(n: usize) -> usize {
    n.to_string().len()
}

fn gutter_span(number: Option<usize>, width: usize, role: SpanRole) -> MdSpan {
    let text = match number {
        Some(n) => format!("{n:>width$}"),
        None => " ".repeat(width),
    };
    MdSpan {
        text,
        style: SpanStyle {
            role,
            ..SpanStyle::default()
        },
        source_range: None,
    }
}

fn overlay_diff(spans: &mut [MdSpan], kind: DiffLineKind) {
    let Some((role, bg)) = diff_style(kind) else {
        return;
    };
    for span in spans {
        span.style.role = role;
        span.style.bg = Some(bg);
    }
}

fn diff_style(kind: DiffLineKind) -> Option<(SpanRole, TerminalColor)> {
    match kind {
        DiffLineKind::Insert => Some((SpanRole::ToolDiffInsert, rgb(DIFF_INSERT_BG))),
        DiffLineKind::Delete => Some((SpanRole::ToolDiffDelete, rgb(DIFF_DELETE_BG))),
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
    use tools::{DiffHunk, DiffLine, DiffLineKind, EditDisplay, EditKind, ToolDisplayData};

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

    fn row_text(line: &ToolLogicalLine) -> String {
        line.spans.iter().map(|span| span.text.as_str()).collect()
    }

    #[test]
    fn edit_hunk_uses_one_line_number_and_no_sign() {
        let lines = render_edit(&sample_update_display());
        let text = lines.iter().map(row_text).collect::<Vec<_>>().join("\n");
        assert_eq!(text, "1  old\n1  new");
        assert!(lines.iter().all(|line| line.hanging_indent == 3));
        let delete = &lines[0];
        let insert = &lines[1];
        assert!(delete.spans.iter().any(|span| {
            span.text == "1"
                && span.style.role == SpanRole::ToolDiffDelete
                && span.style.bg.is_none()
        }));
        assert!(insert.spans.iter().any(|span| {
            span.text == "1"
                && span.style.role == SpanRole::ToolDiffInsert
                && span.style.bg.is_none()
        }));
        assert!(insert.spans.iter().any(|span| {
            span.text == "new"
                && span.style.role == SpanRole::ToolDiffInsert
                && span.style.bg == Some(super::rgb(super::DIFF_INSERT_BG))
        }));
    }

    #[test]
    fn edit_hunk_omits_headers_and_collapses_the_gap() {
        let mut display = sample_update_display();
        display.hunks.push(DiffHunk {
            header: "@@ -20,1 +40,1 @@".into(),
            lines: vec![DiffLine {
                old_line: Some(20),
                new_line: Some(40),
                kind: DiffLineKind::Context,
                text: "later".into(),
            }],
        });
        let lines = render_edit(&display);
        let text = lines.iter().map(row_text).collect::<Vec<_>>().join("\n");
        assert!(!text.contains("@@"), "{text}");
        assert!(text.contains("… 38 unchanged lines"), "{text}");
        assert!(text.contains("40  later"), "{text}");
    }

    #[test]
    fn edit_hunk_gap_uses_singular_for_one_line() {
        let mut display = sample_update_display();
        display.hunks.push(DiffHunk {
            header: String::new(),
            lines: vec![DiffLine {
                old_line: Some(3),
                new_line: Some(3),
                kind: DiffLineKind::Context,
                text: "next".into(),
            }],
        });
        let text = render_edit(&display)
            .iter()
            .map(row_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("… 1 unchanged line\n"), "{text}");
        assert!(!text.contains("unchanged lines"), "{text}");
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
    fn edit_markdown_diff_keeps_syntax_color_on_the_wash() {
        let mut display = sample_update_display();
        display.path = "progress.md".into();
        for line in &mut display.hunks[0].lines {
            line.text = "- **item** — description".into();
        }
        let lines = render_edit(&display);
        for role in [SpanRole::ToolDiffInsert, SpanRole::ToolDiffDelete] {
            let row = lines
                .iter()
                .find(|line| line.spans.iter().any(|span| span.style.role == role))
                .unwrap();
            assert_eq!(row_text(row), "1  - **item** — description");
            let body: Vec<_> = row
                .spans
                .iter()
                .filter(|span| span.text.contains("item"))
                .collect();
            assert!(!body.is_empty());
            assert!(body
                .iter()
                .all(|span| span.style.role == role && span.style.bg.is_some()));
            assert!(body.iter().any(|span| span.style.fg.is_some()));
        }
    }
}
