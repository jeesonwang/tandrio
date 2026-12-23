use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::context::ContextPanel;
use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::extensions_ui::truncate_ellipsis;
use crate::tui::clipboard::CopyKind;
use crate::tui::wrap::wrap_display;

use crate::ui::{InputEvent, OverlayKind, StatusLine, WorktreeRow, WorktreeStatus};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DetailListKind {
    Status(Vec<StatusLine>),
    Worktrees(Vec<WorktreeRow>),
    Context(ContextPanel),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DetailListState {
    pub kind: DetailListKind,
    pub selected: usize,
    pub expanded: bool,
    pub detail_scroll: usize,
}

impl DetailListState {
    pub fn new(mut kind: DetailListKind) -> Self {
        if let DetailListKind::Status(rows) = &mut kind {
            rows.sort_by_key(|(key, _)| key.section());
        }
        Self {
            kind,
            selected: 0,
            expanded: false,
            detail_scroll: 0,
        }
    }

    pub fn overlay_kind(&self) -> OverlayKind {
        match &self.kind {
            DetailListKind::Status(_) => OverlayKind::Status,
            DetailListKind::Worktrees(_) => OverlayKind::Worktrees,
            DetailListKind::Context(_) => OverlayKind::Context,
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn len(&self) -> usize {
        match &self.kind {
            DetailListKind::Status(rows) => rows.len(),
            DetailListKind::Worktrees(rows) => rows.len(),
            DetailListKind::Context(panel) => panel.visible_focuses().len(),
        }
    }

    pub fn entry(&self, index: usize) -> Option<(&str, &str)> {
        match &self.kind {
            DetailListKind::Status(rows) => rows
                .get(index)
                .map(|(key, value)| (key.as_str(), value.as_str())),
            DetailListKind::Worktrees(rows) => rows
                .get(index)
                .map(|row| (row.name.as_str(), row.details.as_str())),
            DetailListKind::Context(_) => None,
        }
    }

    #[cfg(test)]
    pub fn status_lines(&self) -> &[StatusLine] {
        let DetailListKind::Status(rows) = &self.kind else {
            panic!("expected status list")
        };
        rows
    }
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

pub(crate) fn handle_key(
    state: &mut DetailListState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
    clipboard: &mut Option<(CopyKind, String)>,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    if let DetailListKind::Context(panel) = &mut state.kind {
        return super::context::handle_key(panel, key, ctx);
    }
    match key.code {
        KeyCode::Right | KeyCode::Char(' ') if !state.is_empty() => {
            state.expanded = !state.expanded;
            state.detail_scroll = 0;
            None
        }
        KeyCode::Left | KeyCode::Esc if state.expanded => {
            state.expanded = false;
            state.detail_scroll = 0;
            None
        }
        KeyCode::Home => {
            if state.expanded {
                state.detail_scroll = 0;
            } else {
                state.selected = 0;
            }
            None
        }
        KeyCode::End => {
            if state.expanded {
                state.detail_scroll = usize::MAX;
            } else {
                state.selected = state.len().saturating_sub(1);
            }
            None
        }
        KeyCode::Up | KeyCode::Char('k' | 'K') => {
            move_selection(state, -1);
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') => {
            move_selection(state, 1);
            None
        }
        KeyCode::PageUp => {
            move_selection(state, -ctx.page_step);
            None
        }
        KeyCode::PageDown => {
            move_selection(state, ctx.page_step);
            None
        }
        KeyCode::Enter if matches!(state.kind, DetailListKind::Worktrees(_)) && !state.expanded => {
            state.expanded = true;
            state.detail_scroll = 0;
            None
        }
        KeyCode::Enter | KeyCode::Char('c') => {
            if let Some(value) = state.entry(state.selected).map(|(_, v)| v.to_owned()) {
                *clipboard = Some((CopyKind::Selection, value));
            }
            None
        }
        KeyCode::Esc => None,
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut DetailListState, delta: i32) {
    if state.expanded {
        state.detail_scroll = state.detail_scroll.saturating_add_signed(delta as isize);
        return;
    }
    let last = state.len().saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

pub(crate) fn detail_lines(
    theme: ThemePreference,
    state: &DetailListState,
    width: usize,
) -> Vec<Line<'static>> {
    state
        .entry(state.selected)
        .map(|(_, value)| {
            wrap_display(value, width)
                .into_iter()
                .map(|text| Line::styled(text, Style::default().fg(rgb(theme.colors().fg))))
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn draw(
    theme: ThemePreference,
    frame: &mut ratatui::Frame<'_>,
    chrome: &mut crate::tui::modal_window::ModalWindowState,
    hits: &mut Vec<(usize, ratatui::layout::Rect, Option<String>)>,
    state: &mut DetailListState,
) {
    if let DetailListKind::Context(panel) = &mut state.kind {
        super::context::draw(theme, frame, chrome, panel);
        return;
    }
    use crate::tui::modal_window::{
        modal_regions, paint_details, paint_picker_rows, render_modal_window, ModalSizing,
        ModalWindowConfig,
    };
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    let heading = if matches!(state.kind, DetailListKind::Worktrees(_)) {
        "Worktrees"
    } else {
        "Status"
    };
    let title = state
        .entry(state.selected)
        .filter(|_| state.expanded)
        .map(|(key, _)| format!("{heading} · {key}"))
        .unwrap_or_else(|| heading.to_owned());
    let shortcuts: &[&str] = if state.is_empty() {
        &["Esc close"]
    } else if state.expanded {
        &["↑/↓ scroll", "Enter copy", "←/Esc back"]
    } else if matches!(state.kind, DetailListKind::Worktrees(_)) {
        &["↑/↓ select", "Enter details", "c copy", "Esc close"]
    } else {
        &["↑/↓ select", "→ details", "Enter copy value", "Esc close"]
    };
    // Headers affect layout but never occupy selection or clipboard indices.
    let count = state.len();
    let mut headers = Vec::new();
    let mut indices = Vec::new();
    if !state.expanded {
        match &state.kind {
            DetailListKind::Status(rows) => {
                for (index, (key, _)) in rows.iter().enumerate() {
                    let section = key.section();
                    if headers.last() != Some(&section) {
                        indices.push(count + headers.len());
                        headers.push(section);
                    }
                    indices.push(index);
                }
            }
            DetailListKind::Worktrees(_) => indices.extend(0..count),
            DetailListKind::Context(_) => {}
        }
    }
    // Compact chrome uses a narrower gutter and one footer row. Measure
    // wrapped details with that width first, then grow only if necessary.
    let mut sizing = ModalSizing::large();
    let mut details = Vec::new();
    for cap in [15, u16::MAX] {
        sizing.max_height = cap;
        let (popup, body, _) = modal_regions(area, &sizing, shortcuts);
        let rows = if state.expanded {
            details = detail_lines(theme, state, body.width.saturating_sub(1).max(1) as usize);
            details.len()
        } else {
            indices.len()
        };
        if rows <= body.height as usize {
            sizing.max_height = (popup.height - body.height + rows as u16).max(6);
            break;
        }
    }
    let config = ModalWindowConfig {
        title: &title,
        shortcuts,
        sizing,
    };
    let Some(areas) = render_modal_window(theme, frame.buffer_mut(), area, chrome, &config) else {
        return;
    };
    chrome.picker_viewport = Some(areas.content);
    if state.is_empty() {
        crate::tui::modal_window::render_centered_status(
            theme,
            frame.buffer_mut(),
            areas.content,
            &[if matches!(state.kind, DetailListKind::Worktrees(_)) {
                crate::worktree::NO_MANAGED_WORKTREES
            } else {
                "No session information"
            }],
        );
    } else if state.expanded {
        paint_details(
            theme,
            frame,
            areas.content,
            &mut state.detail_scroll,
            details,
        );
    } else {
        if areas.content.height <= 1 {
            indices.retain(|&i| i < count);
        }
        let label_width = (0..state.len())
            .filter_map(|i| state.entry(i))
            .map(|(label, _)| label.width())
            .max()
            .unwrap_or_default()
            .min(areas.content.width as usize / 2);
        let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
        paint_picker_rows(
            theme,
            frame,
            areas.content,
            hits,
            &indices,
            Some(state.selected),
            |i, width, selected| {
                if i >= count {
                    return Line::styled(
                        super::status::section_title(headers[i - count]),
                        Style::default()
                            .fg(rgb(theme.colors().accent_primary))
                            .add_modifier(ratatui::style::Modifier::BOLD),
                    );
                }
                let width = width.saturating_sub(2);
                let mut line = match &state.kind {
                    DetailListKind::Status(rows) => {
                        let (label, value) = &rows[i];
                        super::status::row(
                            theme,
                            &format!("{:<label_width$}", label.as_str()),
                            value,
                            width,
                        )
                    }
                    DetailListKind::Worktrees(rows) => {
                        worktree_line(theme, &rows[i], label_width, width, color)
                    }
                    DetailListKind::Context(_) => unreachable!("context is drawn by context::draw"),
                };
                line.spans
                    .insert(0, Span::raw(if selected { "› " } else { "  " }));
                if selected {
                    line = line.style(
                        Style::default()
                            .bg(rgb(theme.colors().select_bg))
                            .add_modifier(ratatui::style::Modifier::BOLD),
                    );
                }
                line
            },
        );
        hits.retain(|(i, _, _)| *i < count);
    }
}

/// Keep a fixed status column across rows. Drop the owner column first on narrow screens.
fn worktree_line(
    theme: ThemePreference,
    row: &WorktreeRow,
    max_name: usize,
    width: usize,
    color: bool,
) -> Line<'static> {
    let palette = theme.colors();
    let (status, accent) = match row.status {
        WorktreeStatus::Clean => ("clean", palette.accent_success),
        WorktreeStatus::Modified => ("modified", palette.writing),
        WorktreeStatus::Unverifiable => ("unverifiable", palette.retrying),
    };
    let style = |color_value| {
        if color {
            Style::default().fg(rgb(color_value))
        } else {
            Style::default()
        }
    };
    // Fit the longest status first. At minimum width leave enough space
    // for a short repository name even when the status is unknown.
    let status = if width < 19 && row.status == WorktreeStatus::Unverifiable {
        "unknown"
    } else {
        status
    };
    let status_width = if width < 19 { 8 } else { 12 };
    let gap = if width < 19 { 1 } else { 2 };
    // Leave room for "modified locked" as the name grows. Keep the
    // minimum stable when switching from "unknown" to "unverifiable".
    let name_width = max_name.min(width.saturating_sub(17).max(5)).min(width);
    let name = if row.name.width() > name_width {
        row.name.rsplit('/').next().unwrap_or(&row.name)
    } else {
        &row.name
    };
    let name = truncate_ellipsis(name, name_width);
    let status_col = (name_width + gap).min(width);
    let remaining = width - status_col;
    let padding = status_col.saturating_sub(name.width());
    let mut spans = vec![
        Span::styled(name, style(palette.fg)),
        Span::raw(" ".repeat(padding)),
        Span::styled(truncate_ellipsis(status, remaining), style(accent)),
    ];
    let mut used = status.len();
    if row.locked && remaining >= used + 7 {
        let lock_col = (status_width + 1).min(remaining - 6);
        spans.push(Span::raw(" ".repeat(lock_col - used)));
        spans.push(Span::styled("locked", style(palette.accent_primary)));
        used = lock_col + 6;
    }
    let owner_col = status_width + 9;
    if remaining >= owner_col + 8 {
        let owners = match row.sessions {
            0 => "orphaned".to_owned(),
            1 => "1 session".to_owned(),
            n => format!("{n} sessions"),
        };
        if owner_col + owners.len() <= remaining {
            spans.push(Span::raw(" ".repeat(owner_col - used)));
            spans.push(Span::styled(owners, style(palette.dim)));
        }
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn worktree_name_survives_width_transitions() {
        let row = WorktreeRow {
            name: "d88bfec4/work".into(),
            status: WorktreeStatus::Modified,
            locked: true,
            sessions: 1,
            details: String::new(),
        };
        for width in 14..100 {
            let line =
                worktree_line(ThemePreference::Oscura, &row, width / 2, width, false).to_string();
            assert!(
                line.contains("work") && line.contains("modified"),
                "{width}: {line}"
            );
            assert!(!line.ends_with(" L"), "{width}: {line}");
            if width >= 31 {
                assert!(line.contains("locked"), "{width}: {line}");
            }
        }
    }

    #[test]
    fn worktree_columns_fit_plain_and_colored_terminals() {
        let theme = crate::ThemePreference::Oscura;
        let mut row = WorktreeRow {
            name: "项目/示例👩‍💻-long".into(),
            status: WorktreeStatus::Modified,
            locked: true,
            sessions: 2,
            details: String::new(),
        };
        for width in 0..96 {
            let plain = worktree_line(theme, &row, 24, width, false);
            let painted = worktree_line(theme, &row, 24, width, true);
            assert!(plain.width() <= width, "width={width}: {plain:?}");
            assert_eq!(painted.to_string(), plain.to_string());
            assert!(plain.spans.iter().all(|s| s.style.fg.is_none()));
        }
        let line = worktree_line(theme, &row, 24, 70, true);
        assert!(line.to_string().contains("locked"));
        assert!(line
            .spans
            .iter()
            .any(|s| s.style.fg == Some(rgb(theme.colors().writing))));
        let col = line.to_string().split("2 sessions").next().unwrap().width();
        row.name = "abc".into();
        row.status = WorktreeStatus::Unverifiable;
        row.locked = false;
        let other = worktree_line(theme, &row, 24, 70, true);
        assert_eq!(
            other
                .to_string()
                .split("2 sessions")
                .next()
                .unwrap()
                .width(),
            col
        );
        assert!(other.to_string().contains("unverifiable"));
    }
}
