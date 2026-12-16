use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::extensions_ui::truncate_ellipsis;
use crate::tui::card::{plain_selection_row, selection_row};
use crate::ui::{InputEvent, RewindPick};

pub(crate) const ACTION_LABEL: &str = "Rewind";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RewindState {
    Picker {
        points: Vec<RewindPick>,
        selected: usize,
    },
    Confirm {
        target: u64,
        preview: String,
        selected: usize,
        paint: super::ConfirmationPaint,
        presented_warning: Option<&'static str>,
    },
}

impl RewindState {
    pub fn picker(points: Vec<RewindPick>) -> Option<Self> {
        if points.is_empty() {
            return None;
        }
        let selected = points.len() - 1;
        Some(Self::Picker { points, selected })
    }

    pub fn confirm(target: u64, preview: impl Into<String>) -> Self {
        Self::Confirm {
            target,
            preview: preview.into(),
            selected: 1,
            paint: Default::default(),
            presented_warning: None,
        }
    }

    pub(crate) fn target(&self) -> Option<u64> {
        match self {
            Self::Picker { points, selected } => points.get(*selected).map(|p| p.prompt_index),
            Self::Confirm { target, .. } => Some(*target),
        }
    }

    pub fn selected(&self) -> usize {
        match self {
            Self::Picker { selected, .. } | Self::Confirm { selected, .. } => *selected,
        }
    }

    pub fn row_count(&self) -> usize {
        match self {
            Self::Picker { points, .. } => points.len(),
            Self::Confirm { .. } => 2,
        }
    }
}

pub(crate) fn handle_key(
    state: &mut RewindState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
    blocked: bool,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
        KeyCode::PageUp => {
            move_selection(state, -ctx.page_step);
            None
        }
        KeyCode::PageDown => {
            move_selection(state, ctx.page_step);
            None
        }
        KeyCode::Up | KeyCode::Char('k' | 'K') => {
            move_selection(state, -1);
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') => {
            move_selection(state, 1);
            None
        }
        KeyCode::Esc => Some(InputEvent::RewindCancel),
        KeyCode::Enter if matches!(state, RewindState::Confirm { selected: 1, .. }) => {
            Some(InputEvent::RewindCancel)
        }
        KeyCode::Enter if !blocked => activate(state),
        KeyCode::Char('y' | 'Y') if !blocked => confirm_yes(state),
        KeyCode::Char('n' | 'N') => confirm_no(state),
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut RewindState, delta: i32) {
    match state {
        RewindState::Picker { points, selected } => {
            if points.is_empty() {
                return;
            }
            let last = points.len().saturating_sub(1) as i32;
            let next = (*selected as i32).saturating_add(delta).clamp(0, last);
            *selected = next as usize;
        }
        RewindState::Confirm { selected, .. } => {
            let next = (*selected as i32).saturating_add(delta).clamp(0, 1);
            *selected = next as usize;
        }
    }
}

fn activate(state: &mut RewindState) -> Option<InputEvent> {
    match state {
        RewindState::Picker { points, selected } => {
            let pick = points.get(*selected)?;
            let target = pick.prompt_index;
            let preview = pick.preview.clone();
            *state = RewindState::confirm(target, preview);
            None
        }
        RewindState::Confirm { target, .. } => Some(InputEvent::RewindConfirm { target: *target }),
    }
}

fn confirm_yes(state: &RewindState) -> Option<InputEvent> {
    match state {
        RewindState::Confirm { target, .. } => Some(InputEvent::RewindConfirm { target: *target }),
        _ => None,
    }
}

fn confirm_no(state: &RewindState) -> Option<InputEvent> {
    match state {
        RewindState::Confirm { .. } => Some(InputEvent::RewindCancel),
        _ => None,
    }
}

pub(crate) fn title(state: &RewindState, width: usize) -> String {
    match state {
        RewindState::Picker { .. } => "Rewind to which turn?".into(),
        RewindState::Confirm { preview, .. } => confirm_title(preview, width),
    }
}

pub(crate) fn render(
    theme: ThemePreference,
    state: &RewindState,
    inner_width: usize,
    warning: Option<&str>,
) -> Vec<Line<'static>> {
    match state {
        RewindState::Picker { points, .. } => points
            .iter()
            .map(|pick| plain_selection_row(theme, &pick.preview, inner_width))
            .collect(),
        RewindState::Confirm { selected, .. } => {
            let mut rows = Vec::new();
            if let Some(w) = warning {
                rows.push(plain_selection_row(theme, w, inner_width));
            }
            rows.push(selection_row(
                theme,
                ACTION_LABEL,
                "",
                *selected == 0,
                inner_width,
                false,
            ));
            rows.push(selection_row(
                theme,
                "Cancel",
                "",
                *selected == 1,
                inner_width,
                false,
            ));
            rows
        }
    }
}

pub(crate) fn confirm_title(preview: &str, width: usize) -> String {
    const LONG_PREFIX: &str = "Rewind conversation to \u{201C}";
    const SHORT_PREFIX: &str = "Rewind to \u{201C}";
    const SUFFIX: &str = "\u{201D}?";
    let suffix_w = UnicodeWidthStr::width(SUFFIX);
    let prefix = if UnicodeWidthStr::width(LONG_PREFIX) + suffix_w + 2 <= width {
        LONG_PREFIX
    } else {
        SHORT_PREFIX
    };
    let chrome = UnicodeWidthStr::width(prefix) + suffix_w;
    let preview_text = truncate_ellipsis(preview, width.saturating_sub(chrome));
    format!("{prefix}{preview_text}{SUFFIX}")
}

#[cfg(test)]
mod tests {
    use super::{confirm_title, render, RewindState};
    use crate::ui::RewindPick;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn rewind_picker_does_not_split_graphemes_when_narrow() {
        let overlay = RewindState::picker(vec![RewindPick {
            prompt_index: 1,
            preview: "a👨‍👩‍👧‍👦z".into(),
        }])
        .expect("rewind picker");

        let rows = render(crate::ThemePreference::Oscura, &overlay, 3, None);
        let text: String = rows[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();

        assert_eq!(text, "a👨‍👩‍👧‍👦");
        assert_eq!(UnicodeWidthStr::width(text.as_str()), 3);
    }

    #[test]
    fn rewind_confirm_title_truncates_by_display_width() {
        let narrow = confirm_title("中文预览很长很长", 20);
        assert!(UnicodeWidthStr::width(narrow.as_str()) <= 20, "{narrow}");
        assert!(
            narrow.contains('\u{201C}') && narrow.contains('?'),
            "quotes and question mark must survive\n{narrow}"
        );
        let wide = confirm_title("hello", 80);
        assert!(wide.contains("Rewind conversation to"), "{wide}");
    }
}
