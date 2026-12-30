use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::modal_list::{
    backspace_query, dismiss_search, push_query_char, push_query_paste, ModalListState,
};
use crate::tui::modal_window::{
    modal_regions, modal_search_stack, paint_counted_search, paint_details, paint_picker_rows,
    paint_search_divider, render_centered_status, render_empty_modal, render_modal_window,
    ModalListBadge, ModalListRowStyle, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::ui::{InputEvent, ModelPickerEntry};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelState {
    pub current: String,
    pub small: Option<String>,
    pub entries: Vec<ModelPickerEntry>,
    pub selected: usize,
    pub detail_scroll: Option<usize>,
}

impl ModelState {
    pub(crate) fn is_small_selected(&self) -> bool {
        self.entries
            .get(self.selected)
            .is_some_and(|entry| self.small.as_deref() == Some(entry.token.as_str()))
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
        if !self.entries.is_empty() && self.detail_scroll.is_none() {
            push_query_paste(list, chars);
            self.select_match(list);
        }
    }

    fn select_match(&mut self, list: &ModalListState) {
        if let Some(&index) = self.matches(&list.query).first() {
            self.selected = index;
        }
    }

    pub(super) fn replace_entries(
        &mut self,
        entries: Vec<ModelPickerEntry>,
        list: &ModalListState,
    ) {
        let retained = self
            .entries
            .get(self.selected)
            .map(selection_identity)
            .and_then(|identity| {
                entries
                    .iter()
                    .position(|entry| selection_identity(entry) == identity)
            });
        self.entries = entries;
        let rows = self.matches(&list.query);
        if let Some(index) = retained.filter(|index| rows.contains(index)) {
            self.selected = index;
            return;
        }
        // Never carry an open detail page over to a different or filtered-out model.
        self.detail_scroll = None;
        self.selected = rows.first().copied().or(retained).unwrap_or(0);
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
        } else if pos == 0 && delta == -1 {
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
    if super::is_ctrl_x(&key)
        && state.detail_scroll.is_none()
        && !list.search_active
        && state.small.is_some()
        && !state.entries.is_empty()
    {
        return (Some(InputEvent::PickSmallModel(None)), false);
    }
    if overlay_blocks_modified_char(&key) {
        return (None, false);
    }
    if state.entries.is_empty() && state.detail_scroll.is_none() {
        return (None, key.code == KeyCode::Esc);
    }
    match key.code {
        KeyCode::Left | KeyCode::Esc if state.detail_scroll.is_some() => state.detail_scroll = None,
        KeyCode::Esc => {
            if dismiss_search(list).is_none() {
                return (None, true);
            }
        }
        KeyCode::Backspace
            if state.detail_scroll.is_none() && (list.search_active || !list.query.is_empty()) =>
        {
            backspace_query(list);
            state.select_match(list);
        }
        KeyCode::Home if state.detail_scroll.is_some() => state.detail_scroll = Some(0),
        KeyCode::End if state.detail_scroll.is_some() => state.detail_scroll = Some(usize::MAX),
        KeyCode::Up => state.move_by(list, -1),
        KeyCode::Down => state.move_by(list, 1),
        KeyCode::PageUp => state.move_by(list, -ctx.page_step),
        KeyCode::PageDown => state.move_by(list, ctx.page_step),
        KeyCode::Right
            if !list.search_active && state.matches(&list.query).contains(&state.selected) =>
        {
            state.detail_scroll = Some(0)
        }
        KeyCode::Enter
            if state.detail_scroll.is_none()
                && !list.search_active
                && state.matches(&list.query).contains(&state.selected) =>
        {
            return (submit(state), is_current(state));
        }
        KeyCode::Char(' ') if state.detail_scroll.is_none() => {
            if list.search_active {
                push_query_char(list, ' ');
                state.select_match(list);
            } else if state.matches(&list.query).contains(&state.selected) {
                return (submit_small(state), false);
            }
        }
        KeyCode::Char(ch) if state.detail_scroll.is_none() => {
            push_query_char(list, ch);
            state.select_match(list);
        }
        _ => {}
    }
    (None, false)
}

// Keep whole actions in priority order so the shared single-line footer only centers them.
fn compact_model_shortcuts<'a>(full: &[&'a str], width: usize) -> Vec<&'a str> {
    let fits = |labels: &[&str]| {
        let text_width = labels.iter().map(|label| label.width()).sum::<usize>();
        text_width + labels.len().saturating_sub(1) * " · ".width() <= width
    };
    let [_, enter, space, ctrl_x @ .., details, esc] = full else {
        return full.to_vec();
    };
    if fits(full) {
        return full.to_vec();
    }
    if !ctrl_x.is_empty() && fits(&full[1..]) {
        return full[1..].to_vec();
    }
    let candidates: &[&[&str]] = &[
        &[details, enter, space, esc],
        &["→ info", enter, space, esc],
        &[enter, space, esc],
        &[enter, space, "Esc"],
        &["Enter", space, "Esc"],
        &[enter, esc],
        &["Enter", esc],
        &["Enter", "Esc"],
    ];
    candidates
        .iter()
        .copied()
        .find(|labels| fits(labels))
        .unwrap_or_default()
        .to_vec()
}

pub(crate) fn draw(
    theme: ThemePreference,
    frame: &mut ratatui::Frame<'_>,
    chrome: &mut ModalWindowState,
    list: &ModalListState,
    hits: &mut Vec<(usize, ratatui::layout::Rect, Option<String>)>,
    state: &mut ModelState,
) {
    if state.entries.is_empty() && state.detail_scroll.is_none() {
        render_empty_modal(
            theme,
            frame,
            chrome,
            "Model",
            &["No models configured"],
            &["Esc close"],
        );
        return;
    }
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    let indices = state.matches(&list.query);
    let shortcuts: &[&str] = if state.detail_scroll.is_some() {
        &["↑/↓ scroll", "←/Esc back"]
    } else if list.search_active || indices.is_empty() {
        super::search_shortcuts(!indices.is_empty())
    } else if state.is_small_selected() {
        &[
            "↑/↓ select",
            "Enter main",
            "Space clear small",
            "→ details",
            "Esc close",
        ]
    } else if state.small.is_some() {
        &[
            "↑/↓ select",
            "Enter main",
            "Space set small",
            "Ctrl+X clear small",
            "→ details",
            "Esc close",
        ]
    } else {
        &[
            "↑/↓ select",
            "Enter main",
            "Space set small",
            "→ details",
            "Esc close",
        ]
    };
    let sizing = ModalSizing::large().reserve_shortcuts(
        area,
        &[
            "↑/↓ select",
            "Enter main",
            "Space set small",
            "Ctrl+X clear small",
            "→ details",
            "Esc close",
        ],
    );
    let full = super::list_shortcuts(list, shortcuts, true);
    let (popup, _, footer) = modal_regions(area, &sizing, &full);
    let shortcuts = if popup.width >= 20
        && (6..16).contains(&popup.height)
        && !footer.is_empty()
        && state.detail_scroll.is_none()
        && !list.search_active
        && indices.contains(&state.selected)
    {
        compact_model_shortcuts(&full, usize::from(footer.width))
    } else {
        full
    };
    let cfg = ModalWindowConfig {
        title: if state.detail_scroll.is_some() {
            "Model details"
        } else {
            "Model"
        },
        shortcuts: &shortcuts,
        sizing,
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
            let is_small = state.small.as_deref() == Some(entry.token.as_str());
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
                ("Small model", if is_small { "yes" } else { "" }),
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
            let is_small = state.small.as_deref() == Some(entry.token.as_str());
            let style = ModalListRowStyle {
                badge: is_small.then(|| ModalListBadge {
                    text: "[small]",
                    fg: theme.colors().accent_primary,
                }),
                ..Default::default()
            };
            super::paint_modal_leaf(
                theme,
                (&label, &right),
                selected,
                width,
                None,
                style,
                &list.query,
            )
        },
    );
}

// A catalog can gain or lose named providers on refresh. The same display
// token can then refer to a different row, e.g. "foo" versus "default/foo".
fn selection_identity(entry: &ModelPickerEntry) -> (&str, &str) {
    let provider = if entry.token == entry.model_id {
        "default"
    } else {
        &entry.provider
    };
    (provider, &entry.model_id)
}

fn selection_token(entry: &ModelPickerEntry) -> String {
    let (provider, id) = selection_identity(entry);
    format!("{provider}/{id}")
}

pub(crate) fn submit(state: &ModelState) -> Option<InputEvent> {
    let entry = state.entries.get(state.selected)?;
    (entry.token != state.current).then(|| InputEvent::PickModel(selection_token(entry)))
}

pub(crate) fn submit_small(state: &ModelState) -> Option<InputEvent> {
    let entry = state.entries.get(state.selected)?;
    Some(InputEvent::PickSmallModel(
        (!state.is_small_selected()).then(|| selection_token(entry)),
    ))
}

pub(crate) fn is_current(state: &ModelState) -> bool {
    state
        .entries
        .get(state.selected)
        .is_some_and(|entry| entry.token == state.current)
}

#[cfg(test)]
mod tests {
    use super::compact_model_shortcuts;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn model_hint_width_boundaries() {
        for (clear, other_small) in [(false, false), (true, false), (false, true)] {
            let space = if clear {
                "Space clear small"
            } else {
                "Space set small"
            };
            for filtered in [false, true] {
                let esc = if filtered { "Esc clear" } else { "Esc close" };
                let mut full = vec!["↑/↓ select", "Enter main", space];
                if other_small {
                    full.push("Ctrl+X clear small");
                }
                full.extend(["→ details", esc]);

                // Check both sides of every transition, including the widest full line.
                for f in 0..=87 {
                    let expected = match (clear, other_small, f) {
                        (_, true, 86..) | (true, false, 67..) | (false, false, 65..) => {
                            full.join(" · ")
                        }
                        (_, true, 73..) => format!(
                            "Enter main · Space set small · Ctrl+X clear small · → details · {esc}"
                        ),
                        (false, _, 52..) | (true, _, 54..) => {
                            format!("→ details · Enter main · {space} · {esc}")
                        }
                        (false, _, 49..) | (true, _, 51..) => {
                            format!("→ info · Enter main · {space} · {esc}")
                        }
                        (false, _, 40..) | (true, _, 42..) => {
                            format!("Enter main · {space} · {esc}")
                        }
                        (false, _, 34..) | (true, _, 36..) => format!("Enter main · {space} · Esc"),
                        (false, _, 29..) | (true, _, 31..) => format!("Enter · {space} · Esc"),
                        (_, _, 22..) => format!("Enter main · {esc}"),
                        (_, _, 17..) => format!("Enter · {esc}"),
                        (_, _, 11..) => "Enter · Esc".into(),
                        _ => String::new(),
                    };
                    let line = compact_model_shortcuts(&full, f).join(" · ");
                    assert_eq!(line, expected, "F={f}, full={full:?}");
                    assert!(line.width() <= f);
                    assert_eq!(line.contains("Space"), f >= if clear { 31 } else { 29 });
                    assert_eq!(line.contains("Ctrl+X"), other_small && f >= 73);
                    assert!(!filtered || !line.contains("Esc close"));
                }
            }
        }
    }
}
