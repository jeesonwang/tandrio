use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::card::{plain_selection_row_with_detail, truncate_width};
use crate::tui::modal_list::{backspace_query, dismiss_search, push_query_paste, ModalListState};
use crate::tui::modal_window::{
    modal_search_stack, paint_counted_search, paint_details, paint_picker_rows,
    paint_search_divider, render_centered_status, render_modal_window, ModalSizing,
    ModalWindowConfig, ModalWindowState,
};
use crate::ui::{InputEvent, ModelPickerEntry};

/// Blank row, then the `Model Name` line pinned under the list.
pub(crate) const NAME_FOOTER_ROWS: u16 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelState {
    pub current: String,
    pub entries: Vec<ModelPickerEntry>,
    pub selected: usize,
    pub detail_scroll: Option<usize>,
}

impl ModelState {
    fn searchable(&self) -> bool {
        self.entries.len() > crate::tui::card::MAX_BODY_ROWS
    }

    pub(crate) fn is_modal(&self) -> bool {
        self.searchable() || self.detail_scroll.is_some()
    }

    fn matches(&self, query: &str) -> Vec<usize> {
        let query = query.to_lowercase();
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                query.is_empty()
                    || [&entry.model_id, &entry.name, &entry.provider, &entry.token]
                        .iter()
                        .any(|s| s.to_lowercase().contains(&query))
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub(crate) fn search(
        &mut self,
        list: &mut ModalListState,
        chars: impl IntoIterator<Item = char>,
    ) {
        if self.searchable() && self.detail_scroll.is_none() {
            push_query_paste(list, chars);
            self.select_match(list);
        }
    }

    fn select_match(&mut self, list: &ModalListState) {
        if let Some(&index) = self.matches(&list.query).first() {
            self.selected = index;
        }
    }

    pub(crate) fn move_by(&mut self, list: &mut ModalListState, delta: i32) {
        if let Some(scroll) = &mut self.detail_scroll {
            *scroll = scroll.saturating_add_signed(delta as isize);
            return;
        }
        let rows = self.matches(&list.query);
        if rows.is_empty() {
            return;
        }
        let pos = rows.iter().position(|&i| i == self.selected).unwrap_or(0);
        if list.search_active {
            if delta > 0 {
                list.search_active = false;
                self.selected = rows[0];
            }
        } else if pos == 0 && delta == -1 && self.searchable() {
            list.search_active = true;
        } else {
            self.selected = rows[pos
                .saturating_add_signed(delta as isize)
                .min(rows.len() - 1)];
        }
    }
}

pub(crate) fn handle_key(
    state: &mut ModelState,
    list: &mut ModalListState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
) -> (Option<InputEvent>, bool) {
    if overlay_blocks_modified_char(&key) {
        return (None, false);
    }
    match key.code {
        KeyCode::Left | KeyCode::Esc if state.detail_scroll.is_some() => state.detail_scroll = None,
        KeyCode::Esc => {
            if dismiss_search(list).is_none() {
                return (None, true);
            }
        }
        KeyCode::Char('/') if state.searchable() && state.detail_scroll.is_none() => {
            list.search_active = true
        }
        KeyCode::Backspace if list.search_active => {
            backspace_query(list);
            state.select_match(list);
        }
        KeyCode::Home if state.detail_scroll.is_some() => state.detail_scroll = Some(0),
        KeyCode::End if state.detail_scroll.is_some() => state.detail_scroll = Some(usize::MAX),
        KeyCode::Up | KeyCode::Char('k' | 'K') => state.move_by(list, -1),
        KeyCode::Down | KeyCode::Char('j' | 'J') => state.move_by(list, 1),
        KeyCode::PageUp => state.move_by(list, -ctx.page_step),
        KeyCode::PageDown => state.move_by(list, ctx.page_step),
        KeyCode::Right if !list.search_active && !state.matches(&list.query).is_empty() => {
            state.detail_scroll = Some(0)
        }
        KeyCode::Enter
            if state.detail_scroll.is_none()
                && !list.search_active
                && state.matches(&list.query).contains(&state.selected) =>
        {
            return (submit(state), is_current(state));
        }
        _ => {}
    }
    (None, false)
}

pub(crate) fn draw(
    theme: ThemePreference,
    frame: &mut ratatui::Frame<'_>,
    chrome: &mut ModalWindowState,
    list: &ModalListState,
    hits: &mut Vec<(usize, ratatui::layout::Rect, Option<String>)>,
    state: &mut ModelState,
) {
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    let indices = state.matches(&list.query);
    let shortcuts: &[&str] = if state.detail_scroll.is_some() {
        &["↑/↓ scroll", "←/Esc back"]
    } else if list.search_active || indices.is_empty() {
        super::search_shortcuts(!indices.is_empty())
    } else {
        &[
            "/ search",
            "↑/↓ select",
            "→ details",
            "Enter choose",
            "Esc close",
        ]
    };
    let cfg = ModalWindowConfig {
        title: if state.detail_scroll.is_some() {
            "Model details"
        } else {
            "Model"
        },
        shortcuts: &super::list_shortcuts(list, shortcuts, true),
        sizing: ModalSizing::large(),
    };
    let Some(areas) = render_modal_window(theme, frame.buffer_mut(), area, chrome, &cfg) else {
        return;
    };
    chrome.picker_viewport = Some(areas.content);
    if let Some(scroll) = &mut state.detail_scroll {
        if let Some(entry) = state.entries.get(state.selected) {
            let context = entry
                .context_window
                .map(crate::tui::fmt_tokens)
                .unwrap_or_default();
            let lines = [
                ("Model", entry.model_id.as_str()),
                ("Name", entry.name.as_str()),
                (
                    "Provider",
                    if entry.provider.is_empty() {
                        "default"
                    } else {
                        entry.provider.as_str()
                    },
                ),
                ("Context", context.as_str()),
                ("Selection", entry.token.as_str()),
            ]
            .into_iter()
            .filter(|(key, value)| {
                !value.is_empty()
                    && (!matches!(*key, "Name" | "Selection") || *value != entry.model_id)
            })
            .flat_map(|(key, value)| {
                crate::tui::wrap_display(
                    &format!("{key}  {value}"),
                    areas.content.width.saturating_sub(1) as usize,
                )
            })
            .map(Line::from)
            .collect();
            paint_details(theme, frame, areas.content, scroll, lines);
        }
        return;
    }
    let Some((search, divider, body)) = modal_search_stack(areas.content, 0) else {
        return;
    };
    chrome.search_bar_rect = Some(search);
    chrome.picker_viewport = Some(body);
    paint_counted_search(
        theme,
        frame,
        search,
        list,
        indices.len(),
        state.entries.len(),
    );
    paint_search_divider(theme, frame.buffer_mut(), divider);
    if indices.is_empty() {
        render_centered_status(theme, frame.buffer_mut(), body, &["No matching models"]);
        return;
    }
    let selected = (!list.search_active).then_some(state.selected);
    paint_picker_rows(
        theme,
        frame,
        body,
        hits,
        &indices,
        selected,
        |idx, width, selected| {
            let entry = &state.entries[idx];
            let prefix = if entry.token == state.current {
                "✓ "
            } else {
                "  "
            };
            let label = format!("{prefix}{}", entry.model_id);
            let right = match (
                entry.provider.is_empty(),
                entry.name == entry.model_id || entry.name.is_empty(),
            ) {
                (true, true) => String::new(),
                (false, true) => format!("[{}]", entry.provider),
                (true, false) => entry.name.clone(),
                (false, false) => format!("[{}] {}", entry.provider, entry.name),
            };
            super::paint_modal_leaf(
                theme,
                (&label, &right),
                selected,
                width,
                None,
                Default::default(),
                &list.query,
            )
        },
    );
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
            let provider = if entry.provider.is_empty() || state.entries.len() == 1 {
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
    let (r, g, b) = theme.colors().dim;
    let text = if state.entries.len() == 1 {
        let provider = if entry.provider.is_empty() {
            "default"
        } else {
            &entry.provider
        };
        let context = entry
            .context_window
            .map(crate::tui::fmt_tokens)
            .unwrap_or_else(|| "—".into());
        let mut info = format!("  Provider: {provider} · Context: {context}");
        if unicode_width::UnicodeWidthStr::width(info.as_str()) > width {
            info = format!("  {context} ctx · {provider}");
        }
        if !entry.name.is_empty() && entry.name != entry.model_id {
            info.push_str(&format!(" · {}", entry.name));
        }
        truncate_width(&info, width)
    } else {
        let name = if entry.name.is_empty() {
            &entry.model_id
        } else {
            &entry.name
        };
        truncate_width(&format!("  Model Name: {name}"), width)
    };
    vec![
        Line::default(),
        Line::from(Span::styled(text, Style::default().fg(Color::Rgb(r, g, b)))),
    ]
}
