use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

use super::TuiView;

pub(crate) fn key(c: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
}

pub(crate) fn key_code(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

pub(crate) fn key_enter() -> Event {
    key_code(KeyCode::Enter)
}

pub(crate) fn key_mod(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

#[allow(dead_code)]
pub(crate) fn headless(width: u16, height: u16) -> TuiView {
    TuiView::headless_for_test(width, height)
}
