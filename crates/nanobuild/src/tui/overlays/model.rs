use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ModelCatalogEntry;
use crate::tui::card::plain_selection_row_with_detail;
use crate::ui::InputEvent;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelState {
    pub current: String,
    pub entries: Vec<ModelCatalogEntry>,
    pub selected: usize,
}

pub(crate) fn handle_key(
    state: &mut ModelState,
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

pub(crate) fn move_selection(state: &mut ModelState, delta: i32) {
    let last = state.entries.len().saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

pub(crate) fn submit(state: &ModelState) -> Option<InputEvent> {
    let id = state.entries.get(state.selected)?.id.clone();
    if id == state.current {
        None
    } else {
        Some(InputEvent::Line(format!("/model {id}")))
    }
}

pub(crate) fn is_current(state: &ModelState) -> bool {
    state
        .entries
        .get(state.selected)
        .is_some_and(|entry| entry.id == state.current)
}

pub(crate) fn render(state: &ModelState, content_w: usize) -> Vec<Line<'static>> {
    state
        .entries
        .iter()
        .map(|entry| {
            let prefix = if entry.id == state.current {
                "› "
            } else {
                "  "
            };
            let label = format!("{prefix}{}", entry.id);
            let show_name = entry.name != entry.id;
            plain_selection_row_with_detail(
                &label,
                if show_name { entry.name.as_str() } else { "" },
                content_w,
                show_name,
            )
        })
        .collect()
}
