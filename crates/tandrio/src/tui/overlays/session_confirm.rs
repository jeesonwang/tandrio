use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::card::selection_row;
use crate::ui::{InputEvent, NewSessionChoice, OverlayKind};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionAction {
    Delete,
    New(NewSessionChoice),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionConfirmState {
    action: SessionAction,
    pub selected: usize,
    pub paint: super::ConfirmationPaint,
}

impl SessionConfirmState {
    pub fn new(action: SessionAction) -> Self {
        Self {
            action,
            selected: 1,
            paint: Default::default(),
        }
    }

    pub fn kind(&self) -> OverlayKind {
        match self.action {
            SessionAction::Delete => OverlayKind::Delete,
            SessionAction::New(_) => OverlayKind::NewSessionConfirm,
        }
    }

    pub fn title(&self) -> &'static str {
        match self.action {
            SessionAction::Delete => "Delete this session permanently?",
            SessionAction::New(_) => "Start a new session?",
        }
    }

    pub fn label(&self) -> &'static str {
        match self.action {
            SessionAction::Delete => "Delete",
            SessionAction::New(_) => "Stop agents and background tasks",
        }
    }

    fn decision(&self, yes: bool) -> InputEvent {
        match &self.action {
            SessionAction::Delete if yes => InputEvent::DeleteConfirm,
            SessionAction::Delete => InputEvent::DeleteCancel,
            SessionAction::New(choice) => {
                InputEvent::NewSessionDecision(yes.then(|| choice.clone()))
            }
        }
    }
}

pub(crate) fn handle_key(
    state: &mut SessionConfirmState,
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
        KeyCode::Esc => Some(state.decision(false)),
        KeyCode::Enter => Some(state.decision(state.selected == 0)),
        KeyCode::Char('y' | 'Y') => Some(state.decision(true)),
        KeyCode::Char('n' | 'N') => Some(state.decision(false)),
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut SessionConfirmState, delta: i32) {
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, 1) as usize;
}

pub(crate) fn render(
    theme: ThemePreference,
    state: &SessionConfirmState,
    inner_width: usize,
) -> Vec<Line<'static>> {
    vec![
        selection_row(
            theme,
            state.label(),
            match state.action {
                SessionAction::Delete if inner_width >= 45 => "Remove history and return to shell",
                SessionAction::Delete => "Permanent",
                SessionAction::New(_) => "Keep session history",
            },
            state.selected == 0,
            inner_width,
            inner_width >= 20,
        ),
        selection_row(theme, "Cancel", "", state.selected == 1, inner_width, false),
    ]
}
