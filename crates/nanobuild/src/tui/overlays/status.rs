use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::extensions_ui::truncate_ellipsis;
use crate::tui::clipboard::CopyKind;
use crate::tui::{DIM, FG};
use crate::ui::InputEvent;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusState {
    pub lines: Vec<(String, String)>,
    pub selected: usize,
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

pub(crate) fn handle_key(
    state: &mut StatusState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
    clipboard: &mut Option<(CopyKind, String)>,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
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
        KeyCode::Enter | KeyCode::Char('c') => {
            if let Some(value) = state.lines.get(state.selected).map(|(_, v)| v.clone()) {
                *clipboard = Some((CopyKind::Selection, value));
            }
            None
        }
        KeyCode::Esc => None,
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut StatusState, delta: i32) {
    let last = state.lines.len().saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

pub(crate) fn row(label: &str, value: &str, inner_width: usize) -> Line<'static> {
    if inner_width == 0 {
        return Line::default();
    }
    let label = truncate_ellipsis(label, inner_width);
    let mut spans = vec![Span::styled(label.clone(), Style::default().fg(rgb(DIM)))];
    let used = UnicodeWidthStr::width(label.as_str());
    let budget = inner_width.saturating_sub(used.saturating_add(2));
    if budget > 0 && !value.is_empty() {
        let value = truncate_ellipsis(value, budget);
        if !value.is_empty() {
            spans.push(Span::styled(
                format!("  {value}"),
                Style::default().fg(rgb(FG)),
            ));
        }
    }
    Line::from(spans)
}

pub(crate) fn render(state: &StatusState, content_w: usize) -> Vec<Line<'static>> {
    state
        .lines
        .iter()
        .map(|(label, value)| row(label, value, content_w))
        .collect()
}
