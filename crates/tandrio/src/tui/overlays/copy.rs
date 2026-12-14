use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::card::plain_selection_row;
use crate::tui::clipboard::CopyKind;
use crate::ui::InputEvent;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyState {
    pub items: Vec<String>,
    pub selected: usize,
}

pub(crate) fn handle_key(
    state: &mut CopyState,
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
        KeyCode::Esc => None,
        KeyCode::Enter => {
            if let Some(text) = state.items.get(state.selected).cloned() {
                *clipboard = Some((CopyKind::AssistantReply, text));
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut CopyState, delta: i32) {
    let last = state.items.len().saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

pub(crate) fn preview(content: &str) -> String {
    content
        .trim()
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

pub(crate) fn render(
    theme: ThemePreference,
    state: &CopyState,
    content_w: usize,
) -> Vec<Line<'static>> {
    state
        .items
        .iter()
        .map(|item| plain_selection_row(theme, &preview(item), content_w))
        .collect()
}
