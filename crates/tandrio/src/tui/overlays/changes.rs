use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use ratatui::Frame;
use tools::{ChangesAvailability, FileChangeSnapshot, FileChangeStatus, TurnDiffSnapshot};
use unicode_width::UnicodeWidthStr;

use super::overlay_blocks_modified_char;
use crate::config::ThemePreference;
use crate::extensions_ui::truncate_ellipsis;
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_window::{
    modal_regions, render_modal_window, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::wrap::wrap_display;
use crate::tui::ChangesTurnScope;

const CHANGES_MODAL_SHORTCUTS: &[&str] = &["↑/↓ scroll", "→ paths", "Esc close"];
const PATHS_SHORTCUTS: &[&str] = &["↑/↓ scroll", "←/Esc back"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangesState {
    pub scroll: usize,
    pub show_paths: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChangesKeyAction {
    None,
    Close,
}

#[derive(Clone, Copy)]
pub(crate) struct ChangesRenderContext<'a> {
    pub snapshot: &'a TurnDiffSnapshot,
    pub loading_new_turn: bool,
    pub turn_scope: ChangesTurnScope,
    pub parent_session_id: &'a str,
    pub parent_session_name: Option<&'a str>,
    pub in_subagent: bool,
}

struct ChangesContentLayout {
    metadata: Vec<Line<'static>>,
    divider: Option<Rect>,
    body: Rect,
}

enum ChangesBody<'a> {
    Message { text: &'static str, dim: bool },
    Files(Vec<&'a FileChangeSnapshot>),
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

pub(crate) fn sanitize_single_line_display(text: &str) -> String {
    let folded: String = text
        .chars()
        .map(|ch| {
            if matches!(ch, '\n' | '\r' | '\t') {
                ' '
            } else {
                ch
            }
        })
        .collect();
    tools::sanitize_display_text(&folded)
}

fn metadata_lines(
    theme: ThemePreference,
    ctx: &ChangesRenderContext<'_>,
    width: usize,
) -> Vec<Line<'static>> {
    let colors = theme.colors();
    let mut lines = Vec::new();
    if ctx.in_subagent {
        let raw_name = ctx
            .parent_session_name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(ctx.parent_session_id);
        let clean_name = sanitize_single_line_display(raw_name);
        let parent_line = format!("Parent session \u{00b7} {clean_name}");
        for row in wrap_display(&parent_line, width) {
            lines.push(Line::styled(row, Style::default().fg(rgb(colors.fg))));
        }
    }
    let scope_label = match ctx.turn_scope {
        ChangesTurnScope::CurrentTurn => Some("Current turn"),
        ChangesTurnScope::LastCompletedTurn => Some("Last completed turn"),
        ChangesTurnScope::None => None,
    };
    if let Some(label) = scope_label {
        for row in wrap_display(label, width) {
            lines.push(Line::styled(row, Style::default().fg(rgb(colors.fg))));
        }
    }
    for row in wrap_display("Observed write and edit tool changes for this turn.", width) {
        lines.push(Line::styled(row, Style::default().fg(rgb(colors.dim))));
    }
    lines
}

fn content_layout(
    theme: ThemePreference,
    content: Rect,
    ctx: &ChangesRenderContext<'_>,
) -> ChangesContentLayout {
    if content.width < 5 || content.height == 0 {
        return ChangesContentLayout {
            metadata: Vec::new(),
            divider: None,
            body: Rect::default(),
        };
    }
    let mut metadata = metadata_lines(theme, ctx, content.width as usize);
    let avail_h = content.height as usize;
    let (meta_rows, has_divider) = if avail_h > metadata.len() + 1 {
        (metadata.len(), true)
    } else {
        (metadata.len().min(avail_h.saturating_sub(1)), false)
    };
    metadata.truncate(meta_rows);
    let divider = has_divider.then(|| Rect {
        x: content.x,
        y: content.y + meta_rows as u16,
        width: content.width,
        height: 1,
    });
    let body_offset = meta_rows + usize::from(has_divider);
    let body = Rect {
        x: content.x,
        y: content.y + body_offset as u16,
        width: content.width,
        height: content.height.saturating_sub(body_offset as u16),
    };
    ChangesContentLayout {
        metadata,
        divider,
        body,
    }
}

fn resolve_body<'a>(ctx: &'a ChangesRenderContext<'a>) -> ChangesBody<'a> {
    if ctx.loading_new_turn || ctx.snapshot.availability == ChangesAvailability::Loading {
        return ChangesBody::Message {
            text: "Loading turn changes\u{2026}",
            dim: true,
        };
    }
    if ctx.snapshot.availability == ChangesAvailability::Unavailable {
        let text = if ctx.snapshot.turn_id.is_some() {
            "Turn changes incomplete"
        } else {
            "Turn changes unavailable"
        };
        return ChangesBody::Message { text, dim: false };
    }
    if ctx.snapshot.files.is_empty() {
        return ChangesBody::Message {
            text: "No recorded changes this turn",
            dim: true,
        };
    }
    let mut files: Vec<&FileChangeSnapshot> = ctx.snapshot.files.iter().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    ChangesBody::Files(files)
}

fn format_file_row(
    theme: ThemePreference,
    file: &FileChangeSnapshot,
    width: usize,
) -> Line<'static> {
    let colors = theme.colors();
    if width == 0 {
        return Line::default();
    }
    let (status_text, status_color) = match file.status {
        FileChangeStatus::Added => ("Added", colors.diff_insert),
        FileChangeStatus::Modified => ("Modified", colors.writing),
        FileChangeStatus::Deleted => ("Deleted", colors.diff_delete),
        FileChangeStatus::Unknown => ("Unknown", colors.dim),
    };
    let status_col = format!("{status_text:<8}");
    let status_w = UnicodeWidthStr::width(status_col.as_str());
    if width <= status_w {
        return Line::from(Span::styled(
            truncate_ellipsis(&status_col, width),
            Style::default().fg(rgb(status_color)),
        ));
    }
    let mut spans = vec![Span::styled(
        status_col,
        Style::default().fg(rgb(status_color)),
    )];
    let remaining = width.saturating_sub(status_w);
    if remaining <= 2 {
        return Line::from(spans);
    }
    let clean_path = sanitize_single_line_display(&file.path);
    let counts = if file.status == FileChangeStatus::Unknown {
        None
    } else {
        file.additions.zip(file.deletions)
    };
    if let Some((added, deleted)) = counts.map(|(a, d)| (format!("+{a}"), format!("\u{2212}{d}"))) {
        let counts_w = 2 + added.width() + 1 + deleted.width();
        if remaining > 2 + counts_w + 1 {
            let path_budget = remaining - 2 - counts_w;
            let shown_path = truncate_ellipsis(&clean_path, path_budget);
            let shown_path_w = UnicodeWidthStr::width(shown_path.as_str());
            let gap = path_budget.saturating_sub(shown_path_w) + 2;
            spans.push(Span::raw("  "));
            spans.push(Span::styled(
                shown_path,
                Style::default().fg(rgb(colors.fg)),
            ));
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(
                added,
                Style::default().fg(rgb(colors.diff_insert)),
            ));
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                deleted,
                Style::default().fg(rgb(colors.diff_delete)),
            ));
            return Line::from(spans);
        }
    }
    let path_budget = remaining.saturating_sub(2);
    let shown_path = truncate_ellipsis(&clean_path, path_budget);
    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        shown_path,
        Style::default().fg(rgb(colors.fg)),
    ));
    Line::from(spans)
}

fn path_lines(files: &[&FileChangeSnapshot], width: u16) -> Vec<String> {
    files
        .iter()
        .flat_map(|file| {
            wrap_display(
                &sanitize_single_line_display(&file.path),
                width.saturating_sub(1).max(1) as usize,
            )
        })
        .collect()
}

pub(crate) fn viewport_metrics(
    show_paths: bool,
    theme: ThemePreference,
    area: Rect,
    ctx: &ChangesRenderContext<'_>,
) -> (usize, usize) {
    let shortcuts = if show_paths {
        PATHS_SHORTCUTS
    } else {
        CHANGES_MODAL_SHORTCUTS
    };
    let (modal_area, content, _) = modal_regions(area, &ModalSizing::large(), shortcuts);
    if modal_area.width < 20 || modal_area.height < 6 {
        return (0, 0);
    }
    let layout = content_layout(theme, content, ctx);
    let visible_rows = layout.body.height as usize;
    let total_rows = match resolve_body(ctx) {
        ChangesBody::Message { .. } => 0,
        ChangesBody::Files(files) if show_paths => path_lines(&files, layout.body.width).len(),
        ChangesBody::Files(files) => files.len(),
    };
    (visible_rows, total_rows)
}

pub(crate) fn scroll_by(
    state: &mut ChangesState,
    delta: i32,
    visible_rows: usize,
    total_rows: usize,
) {
    let max_scroll = total_rows.saturating_sub(visible_rows);
    state.scroll = state
        .scroll
        .saturating_add_signed(delta as isize)
        .min(max_scroll);
}

pub(crate) fn handle_key(
    state: &mut ChangesState,
    key: KeyEvent,
    page_step: i32,
    total_rows: usize,
) -> ChangesKeyAction {
    if overlay_blocks_modified_char(&key) {
        return ChangesKeyAction::None;
    }
    let step = page_step.max(1) as usize;
    let max_scroll = total_rows.saturating_sub(step);
    state.scroll = state.scroll.min(max_scroll);
    match key.code {
        KeyCode::Right if total_rows > 0 && !state.show_paths => {
            state.show_paths = true;
            state.scroll = 0;
            ChangesKeyAction::None
        }
        KeyCode::Left | KeyCode::Esc if state.show_paths => {
            state.show_paths = false;
            state.scroll = 0;
            ChangesKeyAction::None
        }
        KeyCode::Esc => ChangesKeyAction::Close,
        KeyCode::Up | KeyCode::Char('k' | 'K') => {
            state.scroll = state.scroll.saturating_sub(1);
            ChangesKeyAction::None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') => {
            state.scroll = state.scroll.saturating_add(1).min(max_scroll);
            ChangesKeyAction::None
        }
        KeyCode::PageUp => {
            state.scroll = state.scroll.saturating_sub(step);
            ChangesKeyAction::None
        }
        KeyCode::PageDown => {
            state.scroll = state.scroll.saturating_add(step).min(max_scroll);
            ChangesKeyAction::None
        }
        KeyCode::Home => {
            state.scroll = 0;
            ChangesKeyAction::None
        }
        KeyCode::End => {
            state.scroll = max_scroll;
            ChangesKeyAction::None
        }
        _ => ChangesKeyAction::None,
    }
}

pub(crate) fn render(
    theme: ThemePreference,
    f: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    state: &mut ChangesState,
    ctx: ChangesRenderContext<'_>,
) {
    let colors = theme.colors();
    let area = chrome.available_area.unwrap_or_else(|| f.area());
    let body = resolve_body(&ctx);
    if matches!(body, ChangesBody::Message { .. }) {
        state.show_paths = false;
    }
    let config = ModalWindowConfig {
        title: if state.show_paths {
            "Changed paths"
        } else {
            "Changes this turn"
        },
        shortcuts: if matches!(body, ChangesBody::Message { .. }) {
            &["Esc close"]
        } else if state.show_paths {
            PATHS_SHORTCUTS
        } else {
            CHANGES_MODAL_SHORTCUTS
        },
        sizing: ModalSizing::large(),
    };
    let Some(areas) = render_modal_window(theme, f.buffer_mut(), area, chrome, &config) else {
        return;
    };
    if areas.content.width < 5 || areas.content.height == 0 {
        return;
    }
    let layout = content_layout(theme, areas.content, &ctx);
    let buf = f.buffer_mut();
    for (i, line) in layout.metadata.into_iter().enumerate() {
        let row_area = Rect {
            x: areas.content.x,
            y: areas.content.y + i as u16,
            width: areas.content.width,
            height: 1,
        };
        line.render(row_area, buf);
    }
    if let Some(divider_area) = layout.divider {
        Line::from(Span::styled(
            "\u{2500}".repeat(divider_area.width as usize),
            Style::default().fg(rgb(colors.dim)),
        ))
        .render(divider_area, buf);
    }
    if layout.body.width == 0 || layout.body.height == 0 {
        return;
    }
    match body {
        ChangesBody::Message { text, dim } => {
            state.scroll = 0;
            let text = wrap_display(text, layout.body.width as usize);
            let height = text.len().min(layout.body.height as usize) as u16;
            let area = Rect::new(
                layout.body.x,
                layout.body.y + (layout.body.height - height) / 2,
                layout.body.width,
                height,
            );
            ratatui::widgets::Paragraph::new(text.join("\n"))
                .centered()
                .style(Style::default().fg(rgb(if dim { colors.dim } else { colors.fg })))
                .render(area, buf);
        }
        ChangesBody::Files(files) if state.show_paths => {
            let lines = path_lines(&files, layout.body.width)
                .into_iter()
                .map(Line::from)
                .collect();
            crate::tui::modal_window::paint_details(
                theme,
                f,
                layout.body,
                &mut state.scroll,
                lines,
            );
        }
        ChangesBody::Files(files) => {
            let visible = layout.body.height as usize;
            let max_scroll = files.len().saturating_sub(visible);
            state.scroll = state.scroll.min(max_scroll);
            let thumb = scrollbar_thumb(state.scroll, files.len(), visible);
            let row_width = if thumb.is_some() {
                layout.body.width.saturating_sub(2)
            } else {
                layout.body.width
            };
            for (i, file) in files.iter().skip(state.scroll).take(visible).enumerate() {
                let row_area = Rect {
                    x: layout.body.x,
                    y: layout.body.y + i as u16,
                    width: row_width,
                    height: 1,
                };
                format_file_row(theme, file, row_width as usize).render(row_area, buf);
            }
            if let Some(thumb) = thumb {
                paint_overlay_scrollbar(theme, f, layout.body, thumb);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn format_file_row_truncates_long_path_and_right_aligns_counts() {
        let file = FileChangeSnapshot {
            path: "crates/tandrio/src/tui/overlays/very_long_file_name_for_changes_panel.rs".into(),
            status: FileChangeStatus::Modified,
            additions: Some(123),
            deletions: Some(45),
        };

        let narrow = line_text(&format_file_row(ThemePreference::Oscura, &file, 40));
        assert_eq!(UnicodeWidthStr::width(narrow.as_str()), 40, "{narrow:?}");
        assert!(
            narrow.starts_with("Modified  crates/tandrio/src/"),
            "{narrow:?}"
        );
        assert!(narrow.contains('\u{2026}'), "{narrow:?}");
        assert!(narrow.ends_with("  +123 \u{2212}45"), "{narrow:?}");

        // Exact boundary where remaining == 2 + counts_w + 2 (counts_w = 10 -> width = 22).
        let boundary = line_text(&format_file_row(ThemePreference::Oscura, &file, 22));
        assert_eq!(boundary, "Modified  c\u{2026}  +123 \u{2212}45");
        assert_eq!(UnicodeWidthStr::width(boundary.as_str()), 22);
    }

    #[test]
    fn format_file_row_ultra_narrow_omits_counts_and_truncates_status() {
        let file = FileChangeSnapshot {
            path: "crates/tandrio/src/tui/overlays/very_long_file_name_for_changes_panel.rs".into(),
            status: FileChangeStatus::Modified,
            additions: Some(123),
            deletions: Some(45),
        };

        // Exact boundary where remaining == 2 + counts_w + 1 (counts_w = 10 -> width = 21).
        let no_counts = line_text(&format_file_row(ThemePreference::Oscura, &file, 21));
        assert_eq!(no_counts, "Modified  crates/tan\u{2026}");
        assert_eq!(UnicodeWidthStr::width(no_counts.as_str()), 21);
        assert!(!no_counts.contains('+') && !no_counts.contains('\u{2212}'));

        // remaining == 2 keeps only the status label.
        assert_eq!(
            line_text(&format_file_row(ThemePreference::Oscura, &file, 10)),
            "Modified"
        );

        // width <= status_w truncates the status label itself.
        assert_eq!(
            line_text(&format_file_row(ThemePreference::Oscura, &file, 6)),
            "Modif\u{2026}"
        );
        assert_eq!(
            line_text(&format_file_row(ThemePreference::Oscura, &file, 0)),
            ""
        );
    }

    #[test]
    fn sanitize_single_line_folds_control_whitespace_in_paths_and_parent_names() {
        assert_eq!(
            sanitize_single_line_display("\x1b[31msrc\x1b[0m/\tfile\nname\r.rs"),
            "src/ file name .rs"
        );

        let file = FileChangeSnapshot {
            path: "src/\tdeep\npath\rname.rs".into(),
            status: FileChangeStatus::Added,
            additions: Some(4),
            deletions: Some(1),
        };
        let row = line_text(&format_file_row(ThemePreference::Oscura, &file, 44));
        assert!(!row.contains('\t') && !row.contains('\n') && !row.contains('\r'));
        assert_eq!(UnicodeWidthStr::width(row.as_str()), 44, "{row:?}");
        assert!(row.contains("src/ deep path name.rs"), "{row:?}");
        assert!(row.ends_with("  +4 \u{2212}1"), "{row:?}");

        let snapshot = TurnDiffSnapshot {
            parent_session_id: "parent-1".into(),
            turn_id: Some("turn-1".into()),
            revision: 1,
            availability: ChangesAvailability::Ready,
            files: Vec::new(),
        };
        let ctx = ChangesRenderContext {
            snapshot: &snapshot,
            loading_new_turn: false,
            turn_scope: ChangesTurnScope::CurrentTurn,
            parent_session_id: "parent-1",
            parent_session_name: Some("Fix\tlogin\nbug\rnow"),
            in_subagent: true,
        };
        let meta = metadata_lines(ThemePreference::Oscura, &ctx, 80);
        let parent_line = line_text(&meta[0]);
        assert_eq!(parent_line, "Parent session \u{00b7} Fix login bug now");
        assert!(
            !parent_line.contains('\t')
                && !parent_line.contains('\n')
                && !parent_line.contains('\r')
        );
    }
}
