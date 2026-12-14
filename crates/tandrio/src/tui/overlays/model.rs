use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::card::{plain_selection_row_with_detail, truncate_width};
use crate::ui::{InputEvent, ModelPickerEntry};

/// Blank row, then the `Model Name` line pinned under the list.
pub(crate) const NAME_FOOTER_ROWS: u16 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelState {
    pub current: String,
    pub entries: Vec<ModelPickerEntry>,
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
    let token = state.entries.get(state.selected)?.token.clone();
    if token == state.current {
        None
    } else {
        Some(InputEvent::Line(format!("/model {token}")))
    }
}

pub(crate) fn is_current(state: &ModelState) -> bool {
    state
        .entries
        .get(state.selected)
        .is_some_and(|entry| entry.token == state.current)
}

pub(crate) fn render(
    theme: ThemePreference,
    state: &ModelState,
    content_w: usize,
) -> Vec<Line<'static>> {
    state
        .entries
        .iter()
        .map(|entry| {
            let prefix = if entry.token == state.current {
                "✓ "
            } else {
                "  "
            };
            let label = format!("{prefix}{}", entry.model_id);
            let provider = if entry.provider.is_empty() {
                String::new()
            } else {
                format!("[{}]", entry.provider)
            };
            plain_selection_row_with_detail(
                theme,
                &label,
                &provider,
                content_w,
                !provider.is_empty(),
            )
        })
        .collect()
}

pub(crate) fn name_footer(
    theme: ThemePreference,
    state: &ModelState,
    width: usize,
) -> Vec<Line<'static>> {
    let Some(entry) = state.entries.get(state.selected) else {
        return Vec::new();
    };
    let name = if entry.name.is_empty() {
        entry.model_id.as_str()
    } else {
        entry.name.as_str()
    };
    let (r, g, b) = theme.colors().dim;
    let text = truncate_width(&format!("  Model Name: {name}"), width);
    vec![
        Line::default(),
        Line::from(Span::styled(text, Style::default().fg(Color::Rgb(r, g, b)))),
    ]
}
