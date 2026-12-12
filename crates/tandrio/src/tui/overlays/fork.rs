use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::tui::card::plain_selection_row_with_detail;
use crate::ui::InputEvent;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkState {
    pub title: Option<String>,
    pub dirty: bool,
    pub selected: usize,
}

impl ForkState {
    pub fn new(title: Option<String>, dirty: bool) -> Self {
        Self {
            title,
            dirty,
            selected: 0,
        }
    }
}

pub(crate) fn handle_key(
    state: &mut ForkState,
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
        KeyCode::Esc => Some(InputEvent::ForkCancel),
        KeyCode::Enter => Some(InputEvent::ForkConfirm {
            worktree: state.selected == 1,
            title: state.title.clone(),
        }),
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut ForkState, delta: i32) {
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, 1) as usize;
}

pub(crate) fn render(state: &ForkState, content_w: usize) -> Vec<Line<'static>> {
    let worktree_detail = if state.dirty {
        "uncommitted changes stay (clean HEAD)"
    } else {
        "clean HEAD under ~/.tandrio/worktrees"
    };
    vec![
        plain_selection_row_with_detail(
            "Use current directory",
            "Fork in the current working directory",
            content_w,
            false,
        ),
        plain_selection_row_with_detail(
            "Create new Git worktree",
            worktree_detail,
            content_w,
            true,
        ),
    ]
}
