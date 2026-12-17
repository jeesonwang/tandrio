//! First-run actions for empty MCP and skill lists.
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, rename, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::modal_list::ModalListState;
use crate::tui::modal_window::{
    render_centered_status, render_modal_window, render_read_error as render_scrollable_text,
    ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::ui::InputEvent;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Mcp,
    Skill,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Menu,
    Guide,
    Name,
    Value,
    Review,
}

#[derive(Clone, Default)]
pub(super) struct Setup {
    page: Page,
    name: rename::RenameState,
    value: rename::RenameState,
    error: Option<&'static str>,
}

fn fits(area: Rect) -> bool {
    let (_, content, _) = crate::tui::modal_window::modal_regions(area, &ModalSizing::large(), &[]);
    content.width >= 25 && content.height >= 3
}

impl Setup {
    pub(super) fn editing(&self) -> bool {
        matches!(self.page, Page::Name | Page::Value)
    }

    fn at_menu(&self) -> bool {
        self.page == Page::Menu
    }

    pub(super) fn closes(&self, key: KeyCode, ctx: OverlayCtx<'_>) -> bool {
        key == KeyCode::Esc && (self.at_menu() || !fits(Rect::new(0, 0, ctx.width, ctx.height)))
    }

    fn editor(&mut self) -> Option<&mut rename::RenameState> {
        match self.page {
            Page::Name => Some(&mut self.name),
            Page::Value => Some(&mut self.value),
            _ => None,
        }
    }

    pub(super) fn paste(&mut self, chars: impl Iterator<Item = char>, ctx: OverlayCtx<'_>) {
        if !fits(Rect::new(0, 0, ctx.width, ctx.height)) {
            return;
        }
        if let Some(editor) = self.editor() {
            editor.insert_str(&chars.collect::<String>());
            self.error = None;
        }
    }

    pub(super) fn move_by(&self, list: &mut ModalListState, delta: i32) {
        if self.at_menu() {
            list.selected = list.selected.saturating_add_signed(delta as isize).min(1);
        }
    }

    pub(super) fn handle_key(
        &mut self,
        kind: Kind,
        key: KeyEvent,
        ctx: OverlayCtx<'_>,
        list: &mut ModalListState,
        chrome: &mut ModalWindowState,
    ) -> Option<InputEvent> {
        if !fits(Rect::new(0, 0, ctx.width, ctx.height)) {
            return None;
        }
        if super::is_ctrl_r(&key) {
            return (self.at_menu() && kind == Kind::Skill).then_some(InputEvent::SkillsReload);
        }
        if overlay_blocks_modified_char(&key) {
            return None;
        }
        self.error = None;
        let name = self.name.buffer.trim();
        let value = self.value.buffer.trim();
        match key.code {
            KeyCode::Esc => {
                chrome.error_scroll = None;
                self.page = match self.page {
                    Page::Review => Page::Value,
                    Page::Value => Page::Name,
                    _ => Page::Menu,
                };
                if self.at_menu() {
                    *self = Self::default();
                }
            }
            KeyCode::Enter => match self.page {
                Page::Menu => {
                    self.page = if list.selected == 0 {
                        Page::Name
                    } else {
                        Page::Guide
                    }
                }
                Page::Guide => {}
                Page::Name => {
                    self.error = match kind {
                        Kind::Mcp
                            if !crate::config::valid_mcp_server_name(name) || name.len() > 61 =>
                        {
                            Some("Use 1–61 letters, digits, - or _ (no double _).")
                        }
                        Kind::Skill
                            if name.is_empty()
                                || name.len() > skills::MAX_SKILL_NAME_LEN
                                || skills::normalize_skill_name(name) != name =>
                        {
                            Some("Use 1–64 lowercase letters, digits or single hyphens.")
                        }
                        _ => None,
                    };
                    if self.error.is_none() {
                        self.page = Page::Value;
                    }
                }
                Page::Value => {
                    self.error = match kind {
                        Kind::Mcp => crate::config::new_mcp_http_entry(name, value).err(),
                        Kind::Skill if value.is_empty() => Some("Enter instructions to continue."),
                        _ => None,
                    };
                    if self.error.is_none() {
                        chrome.setup_review_visible = false;
                        self.page = Page::Review;
                    }
                }
                Page::Review if chrome.setup_review_visible => {
                    chrome.setup_review_visible = false;
                    return Some(match kind {
                        Kind::Mcp => InputEvent::AddMcpServer {
                            name: name.into(),
                            url: value.into(),
                        },
                        Kind::Skill => InputEvent::CreateSkill {
                            name: name.into(),
                            instructions: value.into(),
                        },
                    });
                }
                Page::Review => {}
            },
            KeyCode::Up | KeyCode::Char('k') if self.at_menu() => self.move_by(list, -1),
            KeyCode::Down | KeyCode::Char('j') if self.at_menu() => self.move_by(list, 1),
            _ => {
                if let Some(editor) = self.editor() {
                    rename::handle_key(editor, key, ctx);
                }
            }
        }
        None
    }
}

pub(super) struct EmptyPanel<'a> {
    pub kind: Kind,
    pub path: &'a str,
    pub setup: &'a Setup,
    pub read_only: bool,
}

impl EmptyPanel<'_> {
    pub(super) fn render(
        &self,
        theme: ThemePreference,
        frame: &mut Frame<'_>,
        chrome: &mut ModalWindowState,
        list: &ModalListState,
        hits: &mut Vec<(usize, Rect, Option<String>)>,
    ) {
        let mcp = self.kind == Kind::Mcp;
        let (title, heading, hint, actions) = if mcp {
            (
                "MCP servers",
                "No MCP servers configured",
                "Connect external tools and services.",
                ["Add MCP server", "View configuration"],
            )
        } else {
            (
                "Skills",
                "No skills found",
                "Save instructions for recurring tasks.",
                ["Create a skill", "View skill directories"],
            )
        };
        let page = if self.read_only {
            Page::Guide
        } else {
            self.setup.page
        };
        let area = chrome.available_area.unwrap_or_else(|| frame.area());
        let sizing = ModalSizing::large();
        let too_small = !fits(area);
        let shortcuts: &[&str] = match page {
            _ if too_small => &["Esc close"],
            Page::Menu if mcp => &["↑/↓ select", "Enter open", "Esc close"],
            Page::Menu => &["↑/↓ select", "Enter open", "Ctrl+R reload", "Esc close"],
            Page::Guide if self.read_only => &["Esc close"],
            Page::Guide => &["Esc back"],
            Page::Review => &["Enter save", "Esc edit"],
            _ => &["Enter next", "Esc back"],
        };
        let cfg = ModalWindowConfig {
            title,
            shortcuts,
            sizing,
        };
        chrome.setup_review_visible = false;
        let Some(window) = render_modal_window(theme, frame.buffer_mut(), area, chrome, &cfg)
        else {
            return;
        };
        let area = window.content;
        if too_small {
            render_centered_status(theme, frame.buffer_mut(), area, &["Resize to continue"]);
            return;
        }
        let path = crate::tui::sanitize_single_line_display(self.path);
        let name = self.setup.name.buffer.trim();
        let value = self.setup.value.buffer.trim();
        match page {
            Page::Menu => {
                let width = area.width as usize;
                let gap = u16::from(area.height >= 6);
                let show_hint = area.height >= 4 && hint.width() <= width;
                let show_path = area.height >= 7 && path.width() <= width;
                let height =
                    (3 + gap + u16::from(show_hint) + u16::from(show_path)).min(area.height);
                let mut y = area.y + (area.height - height) / 2;
                let mut messages = vec![heading];
                if show_hint {
                    messages.push(hint);
                }
                if show_path {
                    messages.push(&path);
                }
                let rows = messages.len() as u16;
                render_centered_status(
                    theme,
                    frame.buffer_mut(),
                    Rect::new(area.x, y, area.width, rows),
                    &messages,
                );
                y += rows + gap;
                let (r, g, b) = theme.colors().accent_primary;
                for (i, action) in actions.iter().enumerate() {
                    let selected = list.selected == i;
                    let marker = if selected { "› " } else { "" };
                    let label = format!("{marker}{action}");
                    let style = if selected {
                        Style::default()
                            .fg(Color::Rgb(r, g, b))
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    let row = Rect::new(area.x, y, area.width, 1);
                    let w = (label.width() as u16).min(area.width);
                    hits.push((i, Rect::new(area.x + (area.width - w) / 2, y, w, 1), None));
                    frame.render_widget(Line::styled(label, style).centered(), row);
                    y += 1;
                }
            }
            Page::Guide | Page::Review => {
                let text = match (page, mcp) {
                    (Page::Guide, true) => format!("{path}\n\n[mcp_servers.docs]\nurl = \"https://example.com/mcp\"\n\nFor a local server, use command and args instead of url.\nRestart Tandrio after editing."),
                    (Page::Guide, false) => format!("Project\n.tandrio/skills · .agents/skills\n\nUser\n{path}\n~/.agents/skills\n\nUse <name>/SKILL.md, then run /skills reload."),
                    (_, true) => format!("{path}\n\n[mcp_servers.{name}]\nurl = {value:?}\n\nRestart Tandrio to connect."),
                    (_, false) => format!("{path}/{name}/SKILL.md\n\n{value}\n\nManual invocation only · /skills reload to activate."),
                };
                let heading = if self.read_only {
                    heading
                } else if page == Page::Review {
                    "Review before saving"
                } else {
                    actions[1]
                };
                render_scrollable_text(theme, frame, chrome, area, heading, &text);
                chrome.setup_review_visible = page == Page::Review;
            }
            Page::Name | Page::Value => {
                let (editor, label, hint) = match (page, mcp) {
                    (Page::Name, true) => (&self.setup.name, "Server name", "Example: docs"),
                    (Page::Name, false) => (&self.setup.name, "Skill name", "Example: review-diff"),
                    (_, true) => (
                        &self.setup.value,
                        "Server URL",
                        "HTTPS or local HTTP · No secrets",
                    ),
                    (_, false) => (
                        &self.setup.value,
                        "Skill instructions",
                        "Example: Review the diff for bugs.",
                    ),
                };
                let height = area.height.min(5);
                let y = area.y + (area.height - height) / 2;
                frame.render_widget(
                    Line::from(label).centered().style(Modifier::BOLD),
                    Rect::new(area.x, y, area.width, 1),
                );
                let width = area.width.min(56);
                let field = Rect::new(area.x + (area.width - width) / 2, y + 1, width, 1);
                let (mut line, col) = rename::edit_row(theme, editor, (width - 3) as usize, false);
                line.spans.insert(0, "› ".into());
                let (r, g, b) = theme.colors().select_bg;
                frame.render_widget(
                    Paragraph::new(line).style(Style::default().bg(Color::Rgb(r, g, b))),
                    field,
                );
                frame.set_cursor_position((field.x + 2 + col, field.y));
                render_centered_status(
                    theme,
                    frame.buffer_mut(),
                    Rect::new(area.x, y + 2, area.width, height - 2),
                    &[self.setup.error.unwrap_or(hint)],
                );
            }
        }
    }
}
