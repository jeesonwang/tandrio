use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::session_ui::{QueuedKind, QueuedPromptView};
use crate::tui::card::plain_selection_row_with_detail;
use crate::ui::InputEvent;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueState {
    pub selected: usize,
}

pub(crate) fn handle_key(
    state: &mut QueueState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
        KeyCode::Up => {
            move_selection(state, -1, ctx.queued.len());
            None
        }
        KeyCode::Down => {
            move_selection(state, 1, ctx.queued.len());
            None
        }
        KeyCode::PageUp => {
            move_selection(state, -ctx.page_step, ctx.queued.len());
            None
        }
        KeyCode::PageDown => {
            move_selection(state, ctx.page_step, ctx.queued.len());
            None
        }
        KeyCode::Char('j' | 'J') => reorder(state, 1, ctx),
        KeyCode::Char('k' | 'K') => reorder(state, -1, ctx),
        KeyCode::Char('d' | 'D') => selected_id(state, ctx).map(InputEvent::QueueRemove),
        KeyCode::Char('e' | 'E') => selected_id(state, ctx).map(InputEvent::QueueTake),
        KeyCode::Enter => selected_id(state, ctx).map(InputEvent::QueueSendNow),
        KeyCode::Esc => None,
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut QueueState, delta: i32, queued_len: usize) {
    let last = queued_len.saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

fn selected_id(state: &QueueState, ctx: OverlayCtx<'_>) -> Option<String> {
    ctx.queued
        .get(state.selected)
        .map(|item| item.prompt_id.clone())
}

fn reorder(state: &mut QueueState, delta: i32, ctx: OverlayCtx<'_>) -> Option<InputEvent> {
    let selected = state.selected;
    let last = ctx.queued.len().saturating_sub(1) as i32;
    let target = selected as i32 + delta;
    if ctx.queued.is_empty() || target < 0 || target > last {
        return None;
    }
    let prompt_id = ctx.queued.get(selected)?.prompt_id.clone();
    state.selected = target as usize;
    Some(InputEvent::QueueReorder { prompt_id, delta })
}

pub(crate) fn render(queued: &[QueuedPromptView], content_w: usize) -> Vec<Line<'static>> {
    queued
        .iter()
        .map(|item| {
            let skill = item.kind == QueuedKind::Skill;
            plain_selection_row_with_detail(
                &item.preview,
                if skill { "skill" } else { "" },
                content_w,
                skill,
            )
        })
        .collect()
}
