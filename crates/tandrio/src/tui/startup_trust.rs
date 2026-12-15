use std::path::Path;

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::modal_window::{
    modal_list_row_line_with, modal_regions, render_modal_window, ModalListRowKind, ModalSizing,
    ModalWindowConfig, ModalWindowState,
};
use super::wrap_display;
use crate::config::ThemePreference;

pub(crate) enum Action {
    Choose(bool),
    Skip,
    Exit,
    Redraw,
    Ignore,
}

pub(crate) struct TrustCard {
    path: String,
    directory_label: Option<&'static str>,
    mode: shell::PermissionMode,
    selected: usize,
    rows: Option<Rect>,
    window: ModalWindowState,
}

impl TrustCard {
    pub(crate) fn new(root: &Path, mode: shell::PermissionMode) -> Self {
        Self {
            // Quote and escape control characters in directory names.
            path: format!("{root:?}"),
            directory_label: None,
            mode,
            selected: 1,
            rows: None,
            window: ModalWindowState::new(),
        }
    }

    pub(crate) fn set_directory_scope(&mut self, additional: bool) {
        self.directory_label = Some(if additional {
            "Additional writable directory"
        } else {
            "Workspace directory"
        });
    }

    pub(crate) fn clear_layout(&mut self) {
        self.rows = None;
        self.window = ModalWindowState::new();
    }

    pub(crate) fn handle(&mut self, event: Event) -> Action {
        match event {
            Event::Resize(..) => Action::Redraw,
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') {
                    return Action::Exit;
                }
                if !key.modifiers.is_empty() && key.modifiers != KeyModifiers::SHIFT {
                    return Action::Ignore;
                }
                match key.code {
                    KeyCode::Esc => Action::Skip,
                    _ if self.rows.is_none() => Action::Ignore,
                    KeyCode::Char('y' | 'Y' | '1') => Action::Choose(true),
                    KeyCode::Char('n' | 'N' | '2') => Action::Choose(false),
                    KeyCode::Enter => Action::Choose(self.selected == 0),
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.selected = 0;
                        Action::Redraw
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.selected = 1;
                        Action::Redraw
                    }
                    _ => Action::Ignore,
                }
            }
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved => {
                let point = Position::new(mouse.column, mouse.row);
                let previous = self.window.pointer_position.replace(point);
                if self.window.close_button_rect.is_some_and(|button| {
                    previous.is_some_and(|old| button.contains(old)) != button.contains(point)
                }) {
                    Action::Redraw
                } else {
                    Action::Ignore
                }
            }
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
                let point = Position::new(mouse.column, mouse.row);
                if self
                    .window
                    .close_button_rect
                    .is_some_and(|r| r.contains(point))
                {
                    return Action::Skip;
                }
                match self.rows {
                    Some(rows) if rows.contains(point) => Action::Choose(mouse.row == rows.y),
                    _ => Action::Ignore,
                }
            }
            _ => Action::Ignore,
        }
    }

    pub(crate) fn render(&mut self, theme: ThemePreference, frame: &mut Frame<'_>) {
        self.rows = None;
        let area = frame.area();
        let shortcuts = ["↑↓ select", "Enter confirm", "Esc ask later"];
        let mut sizing = ModalSizing {
            max_width: 76,
            ..ModalSizing::compact()
        };
        let (_, body, _) = modal_regions(area, &sizing, &shortcuts);
        let width = body.width as usize;
        let mut lines: Vec<_> = wrap_display(&self.path, width)
            .into_iter()
            .map(|s| Line::from(s).style(Modifier::BOLD))
            .collect();
        if let Some(label) = self.directory_label {
            lines.insert(0, Line::from(label));
        }
        let message = match self.mode {
            shell::PermissionMode::Bypass => {
                "Trust enables always-approve mode. Commands can run without asking.".to_owned()
            }
            mode => format!(
                "Trust enables {} mode and session approvals. Restricted mode asks each time.",
                mode.as_slash_str()
            ),
        };
        lines.push(Line::default());
        if self.directory_label.is_some() {
            lines.extend(
                wrap_display("Each directory must be trusted separately.", width)
                    .into_iter()
                    .map(Line::from),
            );
        }
        lines.extend(wrap_display(&message, width).into_iter().map(Line::from));
        lines.extend(
            wrap_display("Tandrio remembers your choice.", width)
                .into_iter()
                .map(Line::from),
        );
        lines.push(Line::default());
        sizing.max_height = (lines.len() + 6).min(u16::MAX as usize) as u16;
        let config = ModalWindowConfig {
            title: if self.directory_label.is_some() {
                "Trust this directory?"
            } else {
                "Trust this workspace?"
            },
            shortcuts: &shortcuts,
            sizing,
        };
        let Some(body) =
            render_modal_window(theme, frame.buffer_mut(), area, &mut self.window, &config)
        else {
            return;
        };
        let body = body.content;
        // Never accept a choice when the path or actions are clipped.
        if width < 26 || lines.len() + 2 > body.height as usize {
            frame.render_widget(Paragraph::new("Resize · Esc ask later"), body);
            return;
        }
        self.rows = Some(Rect::new(
            body.x,
            body.y + lines.len() as u16,
            body.width,
            2,
        ));
        let allow = if self.directory_label.is_some() {
            "1. Trust directory"
        } else {
            "1. Trust workspace"
        };
        for (index, label) in [allow, "2. Stay restricted"].iter().enumerate() {
            lines.push(modal_list_row_line_with(
                theme,
                (label, if index == 0 { "y" } else { "n" }),
                width,
                self.selected == index,
                ModalListRowKind::Leaf { collapsed: None },
                Default::default(),
                "",
            ));
        }
        frame.render_widget(Paragraph::new(lines), body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::TuiView;
    use crossterm::event::{KeyEvent, MouseEvent};
    use std::time::Instant;

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn workspace_trust_close_button_hover_uses_theme_and_clears_on_leave() {
        use crate::tui::SessionView;
        use ratatui::style::Color;

        let theme = ThemePreference::Paper;
        let mut card = TrustCard::new(Path::new("/work"), shell::PermissionMode::Default);
        let mut view = TuiView::headless_for_test(90, 24);
        view.set_theme(theme);
        view.draw_with_startup_card(Instant::now(), Some(&mut card))
            .unwrap();
        let close = card.window.close_button_rect.unwrap();
        let mouse = |kind, column| {
            Event::Mouse(MouseEvent {
                kind,
                column,
                row: close.y,
                modifiers: KeyModifiers::NONE,
            })
        };
        let button = |view: &TuiView| {
            (close.x..close.right())
                .map(|x| view.test_backend().buffer()[(x, close.y)].style())
                .collect::<Vec<_>>()
        };
        let normal = button(&view);
        assert!(matches!(
            card.handle(mouse(MouseEventKind::Moved, close.x + 2)),
            Action::Redraw
        ));
        view.draw_with_startup_card(Instant::now(), Some(&mut card))
            .unwrap();
        let (r, g, b) = theme.colors().accent_primary;
        for style in button(&view) {
            assert_eq!(style.bg, Some(Color::Rgb(r, g, b)));
            assert!(style.add_modifier.contains(Modifier::BOLD));
        }
        assert!(matches!(
            card.handle(mouse(MouseEventKind::Moved, close.x)),
            Action::Ignore
        ));
        assert!(matches!(
            card.handle(mouse(MouseEventKind::Moved, close.right())),
            Action::Redraw
        ));
        view.draw_with_startup_card(Instant::now(), Some(&mut card))
            .unwrap();
        assert_eq!(button(&view), normal);
        assert!(matches!(
            card.handle(mouse(MouseEventKind::Down(MouseButton::Left), close.x)),
            Action::Skip
        ));
    }

    #[test]
    fn workspace_trust_card_requires_visible_choices_and_explicit_input() {
        let mut card = TrustCard::new(Path::new("/work/项目"), shell::PermissionMode::Bypass);
        let mut view = TuiView::headless_for_test(90, 24);
        view.draw_with_startup_card(Instant::now(), Some(&mut card))
            .unwrap();
        let screen = view.test_backend().to_string();
        for text in [
            "Trust this workspace?",
            "/work/项目",
            "always-approve",
            "Trust workspace",
            "Stay restricted",
        ] {
            assert!(screen.contains(text), "missing {text} in {screen}");
        }
        assert!(matches!(
            card.handle(Event::Paste("y".into())),
            Action::Ignore
        ));
        assert!(matches!(
            card.handle(Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('y'),
                KeyModifiers::NONE,
                KeyEventKind::Repeat,
            ))),
            Action::Ignore
        ));
        assert!(matches!(
            card.handle(key(KeyCode::Enter)),
            Action::Choose(false)
        ));
        assert!(matches!(card.handle(key(KeyCode::Up)), Action::Redraw));
        assert!(matches!(
            card.handle(key(KeyCode::Enter)),
            Action::Choose(true)
        ));
        let rows = card.rows.unwrap();
        for i in 0..2 {
            let event = Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rows.x + 2,
                row: rows.y + i,
                modifiers: KeyModifiers::NONE,
            });
            assert!(matches!(card.handle(event), Action::Choose(yes) if yes == (i == 0)));
        }
        let mut small = TuiView::headless_for_test(30, 6);
        small
            .draw_with_startup_card(Instant::now(), Some(&mut card))
            .unwrap();
        assert!(matches!(
            card.handle(key(KeyCode::Char('y'))),
            Action::Ignore
        ));
        assert!(matches!(card.handle(key(KeyCode::Esc)), Action::Skip));
    }
}
