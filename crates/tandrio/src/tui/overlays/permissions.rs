use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::tui::card::plain_selection_row_with_detail;
use crate::ui::InputEvent;

/// Canonical `/permissions` modes, slash tokens, and card descriptions in display order.
pub const PERMISSION_CHOICES: [(shell::PermissionMode, &str, &str); 4] = [
    (
        shell::PermissionMode::Default,
        "default",
        "Ask before edits and commands",
    ),
    (
        shell::PermissionMode::AcceptEdits,
        "accept-edits",
        "Auto-approve file edits",
    ),
    (
        shell::PermissionMode::Auto,
        "auto",
        "Auto-approve workspace edits and safe tools",
    ),
    (
        shell::PermissionMode::Bypass,
        "always-approve",
        "Skip all permission prompts",
    ),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionsState {
    pub current: shell::PermissionMode,
    pub selected: usize,
}

impl PermissionsState {
    pub fn new(current: shell::PermissionMode) -> Self {
        let selected = PERMISSION_CHOICES
            .iter()
            .position(|(mode, _, _)| *mode == current)
            .unwrap_or(0);
        Self { current, selected }
    }
}

pub(crate) fn handle_key(
    state: &mut PermissionsState,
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

pub(crate) fn move_selection(state: &mut PermissionsState, delta: i32) {
    let last = PERMISSION_CHOICES.len().saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

pub(crate) fn submit(state: &PermissionsState) -> Option<InputEvent> {
    let (mode, _, _) = PERMISSION_CHOICES.get(state.selected)?;
    if *mode == state.current {
        None
    } else {
        Some(InputEvent::Line(format!(
            "/permissions {}",
            mode.as_slash_str()
        )))
    }
}

pub(crate) fn is_current(state: &PermissionsState) -> bool {
    PERMISSION_CHOICES
        .get(state.selected)
        .is_some_and(|(mode, _, _)| *mode == state.current)
}

pub(crate) fn render(state: &PermissionsState, content_w: usize) -> Vec<Line<'static>> {
    PERMISSION_CHOICES
        .iter()
        .map(|(mode, token, detail)| {
            let prefix = if *mode == state.current { "› " } else { "  " };
            let label = if content_w > 18 {
                format!("{prefix}{token:<15}")
            } else {
                format!("{prefix}{token}")
            };
            plain_selection_row_with_detail(&label, detail, content_w, true)
        })
        .collect()
}
