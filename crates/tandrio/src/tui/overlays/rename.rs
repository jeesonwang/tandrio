use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::card::plain_selection_row;
use crate::tui::input_box::edit_window;
use crate::ui::InputEvent;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenameState {
    pub buffer: String,
    pub cursor: usize,
}

impl RenameState {
    pub(crate) fn clamp_cursor(&mut self) {
        if self.cursor > self.buffer.len() {
            self.cursor = self.buffer.len();
        }
        if self.cursor < self.buffer.len() {
            self.cursor = self
                .buffer
                .grapheme_indices(true)
                .map(|(i, _)| i)
                .take_while(|i| *i <= self.cursor)
                .last()
                .unwrap_or(0);
        }
    }

    pub(crate) fn insert_str(&mut self, s: &str) {
        let filtered: String = s
            .chars()
            .filter(|c| *c == '\t' || !c.is_control())
            .collect();
        if filtered.is_empty() {
            return;
        }
        self.clamp_cursor();
        self.buffer.insert_str(self.cursor, &filtered);
        self.cursor += filtered.len();
    }

    pub(crate) fn insert_char(&mut self, c: char) {
        if c.is_control() && c != '\t' {
            return;
        }
        self.clamp_cursor();
        self.buffer.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    pub(crate) fn backspace(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let prev = self.buffer[..self.cursor]
            .graphemes(true)
            .next_back()
            .map(str::len)
            .unwrap_or(0);
        let start = self.cursor - prev;
        self.buffer.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    pub(crate) fn delete(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.buffer.len() {
            return;
        }
        let next = self.buffer[self.cursor..]
            .graphemes(true)
            .next()
            .map(str::len)
            .unwrap_or(0);
        self.buffer
            .replace_range(self.cursor..self.cursor + next, "");
    }

    pub(crate) fn move_left(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let prev = self.buffer[..self.cursor]
            .graphemes(true)
            .next_back()
            .map(str::len)
            .unwrap_or(0);
        self.cursor -= prev;
    }

    pub(crate) fn move_right(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.buffer.len() {
            return;
        }
        let next = self.buffer[self.cursor..]
            .graphemes(true)
            .next()
            .map(str::len)
            .unwrap_or(0);
        self.cursor += next;
    }

    pub(crate) fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub(crate) fn move_end(&mut self) {
        self.cursor = self.buffer.len();
    }
}

pub(crate) fn handle_key(
    state: &mut RenameState,
    key: KeyEvent,
    _ctx: OverlayCtx<'_>,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
        KeyCode::Esc => None,
        KeyCode::Enter => submit(state),
        KeyCode::Backspace => {
            state.backspace();
            None
        }
        KeyCode::Delete => {
            state.delete();
            None
        }
        KeyCode::Left => {
            state.move_left();
            None
        }
        KeyCode::Right => {
            state.move_right();
            None
        }
        KeyCode::Home => {
            state.move_home();
            None
        }
        KeyCode::End => {
            state.move_end();
            None
        }
        KeyCode::Char(c) if !c.is_control() => {
            state.insert_char(c);
            None
        }
        KeyCode::PageUp | KeyCode::PageDown | KeyCode::Up | KeyCode::Down => None,
        _ => None,
    }
}

pub(crate) fn submit(state: &RenameState) -> Option<InputEvent> {
    let title = state.buffer.trim();
    if title.is_empty() {
        None
    } else {
        Some(InputEvent::Line(format!("/rename {title}")))
    }
}

pub(crate) fn edit_row(
    theme: ThemePreference,
    state: &RenameState,
    width: usize,
    compact: bool,
) -> (Line<'static>, u16) {
    let prefix = if compact && width >= 10 {
        "Rename  "
    } else {
        ""
    };
    let (shown, col) = edit_window(
        &state.buffer,
        state.cursor,
        width.saturating_sub(prefix.len()),
    );
    let row = plain_selection_row(theme, &format!("{prefix}{shown}"), width);
    (row, (prefix.len() + col) as u16)
}

#[cfg(test)]
mod tests {
    use super::RenameState;

    fn state(buffer: &str) -> RenameState {
        let cursor = buffer.len();
        let mut state = RenameState {
            buffer: buffer.to_string(),
            cursor,
        };
        state.clamp_cursor();
        state
    }

    #[test]
    fn rename_moves_and_deletes_whole_graphemes() {
        let mut state = state("A👩‍💻B");
        state.move_left();
        state.move_left();
        assert_eq!(state.cursor, 1);
        state.insert_char('X');
        assert_eq!(state.buffer, "AX👩‍💻B");
        state.delete();
        assert_eq!(state.buffer, "AXB");
    }

    #[test]
    fn rename_insert_str_skips_control_chars() {
        let mut state = state("ab");
        state.move_home();
        state.move_right();
        state.insert_str("\u{7}X\nY");
        assert_eq!(state.buffer, "aXYb");
        assert_eq!(state.cursor, 1 + "XY".len());
    }
}
