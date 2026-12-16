use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::card::selection_row;
use crate::ui::InputEvent;

pub(crate) const ACTION_LABEL: &str = "Delete";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteState {
    pub selected: usize,
    pub paint: super::ConfirmationPaint,
}

impl DeleteState {
    pub fn confirm() -> Self {
        Self {
            selected: 1,
            paint: Default::default(),
        }
    }
}

pub(crate) fn handle_key(
    state: &mut DeleteState,
    key: KeyEvent,
    _ctx: OverlayCtx<'_>,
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
        KeyCode::Esc => Some(InputEvent::DeleteCancel),
        KeyCode::Enter => activate(state),
        KeyCode::Char('y' | 'Y') => Some(InputEvent::DeleteConfirm),
        KeyCode::Char('n' | 'N') => Some(InputEvent::DeleteCancel),
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut DeleteState, delta: i32) {
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, 1) as usize;
}

fn activate(state: &DeleteState) -> Option<InputEvent> {
    if state.selected == 1 {
        Some(InputEvent::DeleteCancel)
    } else {
        Some(InputEvent::DeleteConfirm)
    }
}

pub(crate) fn title() -> &'static str {
    "Delete this session permanently?"
}

pub(crate) fn render(
    theme: ThemePreference,
    state: &DeleteState,
    inner_width: usize,
) -> Vec<Line<'static>> {
    vec![
        selection_row(
            theme,
            ACTION_LABEL,
            if inner_width >= 45 {
                "Remove history and return to shell"
            } else {
                "Permanent"
            },
            state.selected == 0,
            inner_width,
            inner_width >= 20,
        ),
        selection_row(theme, "Cancel", "", state.selected == 1, inner_width, false),
    ]
}
