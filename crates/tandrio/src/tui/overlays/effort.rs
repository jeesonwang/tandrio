use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::card::plain_selection_row_with_detail;
use crate::ui::InputEvent;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortState {
    pub current: String,
    pub levels: Vec<String>,
    pub selected: usize,
}

pub(crate) fn handle_key(
    state: &mut EffortState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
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
        KeyCode::Enter => submit(state),
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut EffortState, delta: i32) {
    let last = state.levels.len().saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

pub(crate) fn submit(state: &EffortState) -> Option<InputEvent> {
    let level = state.levels.get(state.selected)?.clone();
    if level == state.current {
        None
    } else {
        Some(InputEvent::Line(format!("/effort {level}")))
    }
}

pub(crate) fn is_current(state: &EffortState) -> bool {
    state
        .levels
        .get(state.selected)
        .is_some_and(|level| level == &state.current)
}

pub(crate) fn render(
    theme: ThemePreference,
    state: &EffortState,
    content_w: usize,
) -> Vec<Line<'static>> {
    state
        .levels
        .iter()
        .map(|level| {
            let prefix = if level == &state.current {
                "✓ "
            } else {
                "  "
            };
            let label = format!("{prefix}{level}");
            plain_selection_row_with_detail(theme, &label, "", content_w, false)
        })
        .collect()
}
