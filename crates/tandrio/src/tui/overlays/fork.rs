use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::config::WorktreePreference;
use crate::tui::card::plain_selection_row_with_detail;
use crate::ui::{InputEvent, WorktreeChoiceKind};

pub(crate) const FORK_CHOICE_COUNT: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkState {
    pub kind: WorktreeChoiceKind,
    pub title: Option<String>,
    pub dirty: bool,
    pub selected: usize,
}

impl ForkState {
    pub fn new(kind: WorktreeChoiceKind, title: Option<String>, dirty: bool) -> Self {
        Self {
            kind,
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
        KeyCode::Enter => {
            let (worktree, remember) = match state.selected {
                0 => (false, None),
                1 => (true, None),
                2 => (true, Some(WorktreePreference::Always)),
                _ => (false, Some(WorktreePreference::Never)),
            };
            Some(InputEvent::ForkConfirm {
                kind: state.kind,
                worktree,
                remember,
                title: state.title.clone(),
            })
        }
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut ForkState, delta: i32) {
    state.selected = (state.selected as i32)
        .saturating_add(delta)
        .clamp(0, (FORK_CHOICE_COUNT - 1) as i32) as usize;
}

pub(crate) fn render(
    theme: ThemePreference,
    state: &ForkState,
    content_w: usize,
) -> Vec<Line<'static>> {
    let current_detail = match state.kind {
        WorktreeChoiceKind::Fork => "Fork in the current working directory",
        WorktreeChoiceKind::New => "Start a new session in the current directory",
    };
    let worktree_detail = if state.dirty {
        "uncommitted changes stay (clean HEAD)"
    } else {
        "clean HEAD under ~/.tandrio/worktrees"
    };
    let always_detail = if state.dirty {
        "remember for /new and /fork · uncommitted changes stay"
    } else {
        "remember for /new and /fork (change in /settings)"
    };
    vec![
        plain_selection_row_with_detail(
            theme,
            "Use current directory",
            current_detail,
            content_w,
            false,
        ),
        plain_selection_row_with_detail(
            theme,
            "Create new Git worktree",
            worktree_detail,
            content_w,
            true,
        ),
        plain_selection_row_with_detail(theme, "Always worktree", always_detail, content_w, true),
        plain_selection_row_with_detail(
            theme,
            "Never worktree",
            "always use current directory for /new and /fork (change in /settings)",
            content_w,
            true,
        ),
    ]
}
