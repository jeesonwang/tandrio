use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use ratatui::Frame;
use tools::{ChangesAvailability, FileChangeSnapshot, FileChangeStatus, TurnDiffSnapshot};
use unicode_width::UnicodeWidthStr;

use super::overlay_blocks_modified_char;
use crate::extensions_ui::truncate_ellipsis;
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_window::{
    modal_regions, render_modal_window, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::wrap::wrap_display;
use crate::tui::{ChangesTurnScope, DIFF_DELETE, DIFF_INSERT, DIM, FG, WRITING};

const CHANGES_MODAL_SHORTCUTS: &[&str] = &["↑/↓ scroll", "Esc close"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangesState {
    pub scroll: usize,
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

fn metadata_lines(ctx: &ChangesRenderContext<'_>, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if ctx.in_subagent {
        let raw_name = ctx
            .parent_session_name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(ctx.parent_session_id);
        let clean_name = tools::sanitize_display_text(raw_name);
        let parent_line = format!("Parent session \u{00b7} {clean_name}");
        for row in wrap_display(&parent_line, width) {
            lines.push(Line::styled(row, Style::default().fg(rgb(FG))));
        }
    }
    let scope_label = match ctx.turn_scope {
        ChangesTurnScope::CurrentTurn => Some("Current turn"),
        ChangesTurnScope::LastCompletedTurn => Some("Last completed turn"),
        ChangesTurnScope::None => None,
    };
    if let Some(label) = scope_label {
        for row in wrap_display(label, width) {
            lines.push(Line::styled(row, Style::default().fg(rgb(FG))));
        }
    }
    for row in wrap_display("Observed write and edit tool changes for this turn.", width) {
        lines.push(Line::styled(row, Style::default().fg(rgb(DIM))));
    }
    lines
}

fn content_layout(content: Rect, ctx: &ChangesRenderContext<'_>) -> ChangesContentLayout {
    if content.width < 5 || content.height == 0 {
        return ChangesContentLayout {
            metadata: Vec::new(),
            divider: None,
            body: Rect::default(),
        };
    }
    let mut metadata = metadata_lines(ctx, content.width as usize);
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

fn format_file_row(file: &FileChangeSnapshot, width: usize) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let (status_text, status_color) = match file.status {
        FileChangeStatus::Added => ("Added", DIFF_INSERT),
        FileChangeStatus::Modified => ("Modified", WRITING),
        FileChangeStatus::Deleted => ("Deleted", DIFF_DELETE),
        FileChangeStatus::Unknown => ("Unknown", DIM),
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
    let clean_path = tools::sanitize_display_text(&file.path);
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
            spans.push(Span::styled(shown_path, Style::default().fg(rgb(FG))));
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(added, Style::default().fg(rgb(DIFF_INSERT))));
            spans.push(Span::raw(" "));
            spans.push(Span::styled(deleted, Style::default().fg(rgb(DIFF_DELETE))));
            return Line::from(spans);
        }
    }
    let path_budget = remaining.saturating_sub(2);
    let shown_path = truncate_ellipsis(&clean_path, path_budget);
    spans.push(Span::raw("  "));
    spans.push(Span::styled(shown_path, Style::default().fg(rgb(FG))));
    Line::from(spans)
}

pub(crate) fn viewport_metrics(area: Rect, ctx: &ChangesRenderContext<'_>) -> (usize, usize) {
    let (modal_area, content, _) =
        modal_regions(area, &ModalSizing::large(), CHANGES_MODAL_SHORTCUTS);
    if modal_area.width < 20 || modal_area.height < 6 {
        return (0, 0);
    }
    let layout = content_layout(content, ctx);
    let visible_rows = layout.body.height as usize;
    let total_rows = match resolve_body(ctx) {
        ChangesBody::Message { .. } => 0,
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
    f: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    state: &mut ChangesState,
    ctx: ChangesRenderContext<'_>,
) {
    let area = chrome.available_area.unwrap_or_else(|| f.area());
    let config = ModalWindowConfig {
        title: "Changes this turn",
        shortcuts: CHANGES_MODAL_SHORTCUTS,
        sizing: ModalSizing::large(),
    };
    let Some(areas) = render_modal_window(f.buffer_mut(), area, chrome, &config) else {
        return;
    };
    if areas.content.width < 5 || areas.content.height == 0 {
        return;
    }
    let layout = content_layout(areas.content, &ctx);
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
            Style::default().fg(rgb(DIM)),
        ))
        .render(divider_area, buf);
    }
    if layout.body.width == 0 || layout.body.height == 0 {
        return;
    }
    match resolve_body(&ctx) {
        ChangesBody::Message { text, dim } => {
            state.scroll = 0;
            let style = Style::default().fg(rgb(if dim { DIM } else { FG }));
            for (i, row) in wrap_display(text, layout.body.width as usize)
                .into_iter()
                .take(layout.body.height as usize)
                .enumerate()
            {
                let row_area = Rect {
                    x: layout.body.x,
                    y: layout.body.y + i as u16,
                    width: layout.body.width,
                    height: 1,
                };
                Line::styled(row, style).render(row_area, buf);
            }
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
                format_file_row(file, row_width as usize).render(row_area, buf);
            }
            if let Some(thumb) = thumb {
                paint_overlay_scrollbar(f, layout.body, thumb);
            }
        }
    }
}
