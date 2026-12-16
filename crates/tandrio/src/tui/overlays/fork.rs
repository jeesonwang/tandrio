use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::Line;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::{ThemePreference, WorktreePreference};
use crate::tui::card::{layout_card, plain_selection_row, truncate_width, CardLayout};
use crate::ui::{InputEvent, WorktreeChoiceKind};

const CHOICES: [&str; 2] = ["Current directory", "New Git worktree"];
pub(crate) const BODY_ROWS: usize = CHOICES.len() + 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkState {
    pub kind: WorktreeChoiceKind,
    pub title: Option<String>,
    pub dirty: bool,
    pub selected: usize,
    pub remember: bool,
}

impl ForkState {
    pub fn new(kind: WorktreeChoiceKind, title: Option<String>, dirty: bool) -> Self {
        Self {
            kind,
            title,
            dirty,
            selected: 0,
            remember: false,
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
        KeyCode::Char(' ') => {
            state.remember = !state.remember;
            None
        }
        KeyCode::Enter => {
            let worktree = state.selected == 1;
            let remember = state.remember.then_some(if worktree {
                WorktreePreference::Always
            } else {
                WorktreePreference::Never
            });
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
        .clamp(0, (CHOICES.len() - 1) as i32) as usize;
}

pub(crate) fn click(state: &mut ForkState, row: usize) {
    if row < CHOICES.len() {
        state.selected = row;
    } else {
        // Only the checkbox and the two choices have hit targets.
        state.remember = !state.remember;
    }
}

fn description(state: &ForkState, width: usize) -> &'static str {
    let (full, short) = match (state.selected, state.dirty) {
        (0, true) => (
            "Keep working with uncommitted changes.",
            "Keep local changes.",
        ),
        (0, false) => ("Use the existing checkout.", "Use this checkout."),
        (_, true) => (
            "Start from HEAD without uncommitted changes.",
            "Local changes stay here.",
        ),
        (_, false) => (
            "Start from HEAD in a separate directory.",
            "Start from HEAD.",
        ),
    };
    if width >= full.len() {
        full
    } else {
        short
    }
}

pub(crate) fn render(
    theme: ThemePreference,
    state: &ForkState,
    content_w: usize,
    area: Rect,
) -> (Vec<Line<'static>>, CardLayout) {
    let mut layout = layout_card(area, 0, BODY_ROWS, 0, 0);
    let rows = layout.visible_body.len();
    if rows == 1 && state.selected != 0 {
        layout = layout_card(area, 0, CHOICES.len(), 0, state.selected);
    }
    let mut lines = Vec::with_capacity(BODY_ROWS);
    for (index, label) in CHOICES.iter().enumerate() {
        // Keep a pending preference visible even on a one-row card.
        if rows <= CHOICES.len() && state.remember && index == state.selected {
            lines.push(plain_selection_row(theme, &format!("☑ {label}"), content_w));
        } else {
            lines.push(plain_selection_row(theme, label, content_w));
        }
    }

    let (r, g, b) = theme.colors().muted;
    let muted = Color::Rgb(r, g, b);
    if rows >= 5 {
        lines.push(Line::default());
    }
    if rows >= 4 {
        lines.push(Line::styled(
            truncate_width(description(state, content_w), content_w),
            muted,
        ));
    }
    if rows >= 6 {
        lines.push(Line::default());
    }
    if rows > CHOICES.len() {
        let checkbox = if state.remember { "☑" } else { "☐" };
        let label = if content_w >= 29 {
            "Remember for /new and /fork"
        } else {
            "Remember choice"
        };
        let text = format!("{checkbox} {label}");
        lines.push(Line::styled(truncate_width(&text, content_w), muted));
    }
    layout
        .row_hits
        .retain(|(row, _)| *row < CHOICES.len() || *row == lines.len() - 1);
    (lines, layout)
}
