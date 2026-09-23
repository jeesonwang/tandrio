use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::{
    modal_hit, overlay_blocks_modified_char, paint_modal_header, paint_modal_leaf, OverlayCtx,
    SEARCH_MODAL_SHORTCUTS,
};
use crate::settings_menu::{group_of, rows, SettingId, SettingsSnapshot};
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_list::{
    backspace_query, dismiss_search, ensure_visible, move_selection as move_list_selection,
    push_query_char, push_query_paste, retain_selection, selected_row, set_fold,
    step_search_or_list, sync_selection, toggle_fold, visible_rows, ModalGroup, ModalLeaf,
    ModalListState, VisibleRow,
};
use crate::tui::modal_window::{
    modal_regions, modal_search_stack, paint_search_bar, paint_search_divider, render_modal_window,
    ModalListRightAlign, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::{permission_label, DIM};
use crate::ui::InputEvent;

const SETTINGS_MODAL_SHORTCUTS: &[&str] = &["↑/↓ nav", "←/→ fold", "Enter cycle", "Esc close"];

struct SettingsLeafPrep {
    id: &'static str,
    label: &'static str,
    value: String,
}

struct SettingsGroupPrep {
    id: String,
    label: String,
    /// Group label plus each leaf label and current value.
    search: String,
    leaves: Vec<SettingsLeafPrep>,
}

struct SettingsPrep {
    groups: Vec<SettingsGroupPrep>,
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

fn leaf_id(id: SettingId) -> &'static str {
    match id {
        SettingId::Permission => "permission",
        SettingId::FollowUp => "follow-up",
        SettingId::StartupModel => "startup-model",
        SettingId::Threshold => "threshold",
        SettingId::RunEdit => "run-edit",
        SettingId::Theme => "theme",
    }
}

fn id_from(item_id: &str) -> Option<SettingId> {
    Some(match item_id {
        "permission" => SettingId::Permission,
        "follow-up" => SettingId::FollowUp,
        "startup-model" => SettingId::StartupModel,
        "threshold" => SettingId::Threshold,
        "run-edit" => SettingId::RunEdit,
        "theme" => SettingId::Theme,
        _ => return None,
    })
}

fn value_text(snapshot: &SettingsSnapshot, id: SettingId) -> String {
    match id {
        SettingId::Permission => {
            permission_label(snapshot.permission_bypass, snapshot.permission_accept_edits)
                .to_string()
        }
        SettingId::FollowUp => snapshot.follow_up.as_str().to_string(),
        SettingId::StartupModel => snapshot.startup_model.clone(),
        SettingId::Threshold => {
            let threshold = snapshot.threshold;
            format!("{threshold}%")
        }
        SettingId::RunEdit => snapshot.run_edit.as_str().to_string(),
        SettingId::Theme => snapshot.theme.as_str().to_string(),
    }
}

fn prepare_settings(snapshot: &SettingsSnapshot) -> SettingsPrep {
    let mut groups: Vec<SettingsGroupPrep> = Vec::new();
    for (label, id) in rows() {
        let group_label = group_of(*id);
        if groups.last().map(|group| group.label.as_str()) != Some(group_label) {
            groups.push(SettingsGroupPrep {
                id: group_label.to_string(),
                label: group_label.to_string(),
                search: String::new(),
                leaves: Vec::new(),
            });
        }
        let value = value_text(snapshot, *id);
        groups
            .last_mut()
            .expect("group")
            .leaves
            .push(SettingsLeafPrep {
                id: leaf_id(*id),
                label,
                value,
            });
    }
    for group in &mut groups {
        let mut parts = Vec::with_capacity(1 + group.leaves.len().saturating_mul(2));
        parts.push(group.label.clone());
        for leaf in &group.leaves {
            parts.push(leaf.label.to_string());
            parts.push(leaf.value.clone());
        }
        group.search = parts.join(" ");
    }
    SettingsPrep { groups }
}

fn settings_groups(prep: &SettingsPrep) -> Vec<ModalGroup<'_>> {
    prep.groups
        .iter()
        .map(|group| ModalGroup {
            id: group.id.as_str(),
            label: group.label.as_str(),
            items: group
                .leaves
                .iter()
                .map(|leaf| ModalLeaf {
                    id: leaf.id,
                    search_text: group.search.as_str(),
                })
                .collect(),
        })
        .collect()
}

fn find_leaf(item_id: &str) -> Option<(&'static str, SettingId)> {
    rows()
        .iter()
        .find_map(|(label, id)| (leaf_id(*id) == item_id).then_some((*label, *id)))
}

fn paint_settings_row(
    snapshot: &SettingsSnapshot,
    row: &VisibleRow,
    selected: bool,
    width: usize,
) -> Line<'static> {
    match row {
        VisibleRow::Header {
            group_id,
            count,
            collapsed,
        } => paint_modal_header(
            &format!("{group_id} ({count})"),
            *collapsed,
            selected,
            width,
        ),
        VisibleRow::Leaf { item_id, .. } => {
            let Some((label, id)) = find_leaf(item_id) else {
                return paint_modal_leaf(
                    item_id,
                    "",
                    selected,
                    width,
                    None,
                    ModalListRightAlign::Trailing,
                    None,
                    false,
                );
            };
            let value = value_text(snapshot, id);
            paint_modal_leaf(
                label,
                &value,
                selected,
                width,
                None,
                ModalListRightAlign::Trailing,
                None,
                false,
            )
        }
    }
}

fn list_view_rows(width: u16, height: u16, search_active: bool) -> usize {
    let (_, content, _) = modal_regions(
        Rect::new(0, 0, width, height),
        &ModalSizing::large(),
        if search_active {
            SEARCH_MODAL_SHORTCUTS
        } else {
            SETTINGS_MODAL_SHORTCUTS
        },
    );
    modal_search_stack(content, 0)
        .map(|(_, _, list)| list.height as usize)
        .unwrap_or(1)
}

#[cfg(test)]
pub(crate) fn handle_key(
    snapshot: &SettingsSnapshot,
    key: KeyEvent,
    modal_list: &mut ModalListState,
    modal_chrome: &mut ModalWindowState,
) -> Option<InputEvent> {
    handle_key_at(snapshot, key, modal_list, modal_chrome, 80, 24)
}

pub(crate) fn handle_key_at(
    snapshot: &SettingsSnapshot,
    key: KeyEvent,
    modal_list: &mut ModalListState,
    modal_chrome: &mut ModalWindowState,
    width: u16,
    height: u16,
) -> Option<InputEvent> {
    let _ = modal_chrome;
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    let prep = prepare_settings(snapshot);
    let groups = settings_groups(&prep);
    let old = visible_rows(&groups, modal_list);
    sync_selection(modal_list, &old);
    let list_view_rows = list_view_rows(width, height, modal_list.search_active);
    let mut query_changed = false;
    let mut fold_changed = false;
    match key.code {
        KeyCode::Up => {
            if step_search_or_list(modal_list, &old, -1) {
                ensure_visible(modal_list, old.len(), list_view_rows);
            }
        }
        KeyCode::Down => {
            if step_search_or_list(modal_list, &old, 1) {
                ensure_visible(modal_list, old.len(), list_view_rows);
            }
        }
        KeyCode::PageUp => {
            modal_list.search_active = false;
            move_list_selection(modal_list, &old, -(list_view_rows.max(1) as i32));
            ensure_visible(modal_list, old.len(), list_view_rows);
        }
        KeyCode::PageDown => {
            modal_list.search_active = false;
            move_list_selection(modal_list, &old, list_view_rows.max(1) as i32);
            ensure_visible(modal_list, old.len(), list_view_rows);
        }
        KeyCode::Left | KeyCode::Char('h' | 'H') => {
            if selected_row(&old, modal_list).is_some_and(VisibleRow::is_header) {
                if let Some(id) =
                    selected_row(&old, modal_list).map(|row| row.group_id().to_string())
                {
                    set_fold(modal_list, &id, true);
                    fold_changed = true;
                }
            } else if let KeyCode::Char(ch) = key.code {
                push_query_char(modal_list, ch);
                query_changed = true;
            }
        }
        KeyCode::Right | KeyCode::Char('l' | 'L') => {
            if selected_row(&old, modal_list).is_some_and(VisibleRow::is_header) {
                if let Some(id) =
                    selected_row(&old, modal_list).map(|row| row.group_id().to_string())
                {
                    set_fold(modal_list, &id, false);
                    fold_changed = true;
                }
            } else if let KeyCode::Char(ch) = key.code {
                push_query_char(modal_list, ch);
                query_changed = true;
            }
        }
        KeyCode::Enter => {
            if modal_list.search_active {
                let rows = visible_rows(&groups, modal_list);
                modal_list.search_active = false;
                if let Some(index) = rows
                    .iter()
                    .position(|row| matches!(row, VisibleRow::Leaf { .. }))
                {
                    modal_list.selected = index;
                    ensure_visible(modal_list, rows.len(), list_view_rows);
                }
            } else if let Some(VisibleRow::Header { group_id, .. }) = selected_row(&old, modal_list)
            {
                toggle_fold(modal_list, group_id);
                fold_changed = true;
            } else if let Some(VisibleRow::Leaf { item_id, .. }) = selected_row(&old, modal_list) {
                if let Some(id) = id_from(item_id) {
                    return Some(InputEvent::CycleSetting(id));
                }
            }
        }
        KeyCode::Char(' ') => {
            if modal_list.search_active {
                push_query_char(modal_list, ' ');
                query_changed = true;
            } else if let Some(VisibleRow::Leaf { item_id, .. }) = selected_row(&old, modal_list) {
                if let Some(id) = id_from(item_id) {
                    return Some(InputEvent::CycleSetting(id));
                }
            }
        }
        KeyCode::Backspace => {
            backspace_query(modal_list);
            query_changed = true;
        }
        KeyCode::Esc => {
            if let Some(changed) = dismiss_search(modal_list) {
                query_changed = changed;
            } else {
                return None;
            }
        }
        KeyCode::Char(ch) => {
            push_query_char(modal_list, ch);
            query_changed = true;
        }
        _ => {}
    }
    if query_changed || fold_changed {
        let new = visible_rows(&groups, modal_list);
        retain_selection(modal_list, &old, &new);
        ensure_visible(modal_list, new.len(), list_view_rows);
    }
    None
}

pub(crate) fn move_selection(
    snapshot: &SettingsSnapshot,
    delta: i32,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    let prep = prepare_settings(snapshot);
    let groups = settings_groups(&prep);
    let rows = visible_rows(&groups, modal_list);
    sync_selection(modal_list, &rows);
    move_list_selection(modal_list, &rows, delta);
    let list_view_rows = list_view_rows(ctx.width, ctx.height, modal_list.search_active);
    ensure_visible(modal_list, rows.len(), list_view_rows);
}

pub(crate) fn push_query_chars(
    snapshot: &SettingsSnapshot,
    chars: impl IntoIterator<Item = char>,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    let prep = prepare_settings(snapshot);
    let groups = settings_groups(&prep);
    let old = visible_rows(&groups, modal_list);
    push_query_paste(modal_list, chars);
    let new = visible_rows(&groups, modal_list);
    retain_selection(modal_list, &old, &new);
    let list_view_rows = list_view_rows(ctx.width, ctx.height, modal_list.search_active);
    ensure_visible(modal_list, new.len(), list_view_rows);
}

pub(crate) fn render(
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    list: &mut ModalListState,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    snapshot: &SettingsSnapshot,
) {
    let cfg = ModalWindowConfig {
        title: "Settings",
        shortcuts: if list.search_active {
            SEARCH_MODAL_SHORTCUTS
        } else {
            SETTINGS_MODAL_SHORTCUTS
        },
        sizing: ModalSizing::large(),
    };
    let area = frame.area();
    let Some(areas) = render_modal_window(frame.buffer_mut(), area, chrome, &cfg) else {
        return;
    };
    let content = areas.content;
    if content.width == 0 || content.height == 0 {
        return;
    }
    let prep = prepare_settings(snapshot);
    let groups = settings_groups(&prep);
    let rows = visible_rows(&groups, list);
    sync_selection(list, &rows);
    let Some((search, divider, list_area)) = modal_search_stack(content, 0) else {
        return;
    };
    chrome.search_bar_rect = Some(search);
    paint_search_bar(frame, search, &list.query, list.search_active);
    paint_search_divider(frame.buffer_mut(), divider);
    let view_rows = list_area.height as usize;
    ensure_visible(list, rows.len(), view_rows);
    let thumb = scrollbar_thumb(list.scroll, rows.len(), view_rows);
    let inner_w = if thumb.is_some() {
        list_area.width.saturating_sub(1) as usize
    } else {
        list_area.width as usize
    };
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "No matches",
                ratatui::style::Style::default().fg(rgb(DIM)),
            )),
            list_area,
        );
        return;
    }
    let start = list.scroll.min(rows.len().saturating_sub(1));
    let end = start.saturating_add(view_rows).min(rows.len());
    for (offset, row) in rows[start..end].iter().enumerate() {
        let selected = !list.search_active && start + offset == list.selected;
        let line = paint_settings_row(snapshot, row, selected, inner_w);
        let row_rect = Rect {
            x: list_area.x,
            y: list_area.y.saturating_add(offset as u16),
            width: list_area.width,
            height: 1,
        };
        hits.push(modal_hit(start + offset, row_rect, row));
        frame.render_widget(Paragraph::new(line), row_rect);
    }
    if let Some(thumb) = thumb {
        paint_overlay_scrollbar(frame, list_area, thumb);
    }
}

#[cfg(test)]
pub(crate) fn sample_snapshot() -> SettingsSnapshot {
    SettingsSnapshot {
        permission_bypass: false,
        permission_accept_edits: false,
        follow_up: crate::config::FollowUpBehavior::Queue,
        startup_model: "grok-4".into(),
        startup_choices: vec!["grok-4".into(), "grok-3".into()],
        threshold: 85,
        run_edit: crate::config::RunEditCards::Expanded,
        theme: crate::config::ThemePreference::Oscura,
    }
}

#[cfg(test)]
fn render_lines(snapshot: &SettingsSnapshot, width: usize) -> Vec<String> {
    let prep = prepare_settings(snapshot);
    let groups = settings_groups(&prep);
    let list = ModalListState::new();
    visible_rows(&groups, &list)
        .iter()
        .map(|row| {
            paint_settings_row(snapshot, row, false, width)
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use crate::settings_menu::SettingId;
    use crate::ui::InputEvent;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn settings_enter_and_space_cycle_without_closing() {
        let snap = sample_snapshot();
        let mut list = ModalListState::new();
        let mut chrome = ModalWindowState::new();
        let event = handle_key(&snap, key(KeyCode::Enter), &mut list, &mut chrome);
        assert_eq!(event, Some(InputEvent::CycleSetting(SettingId::Permission)));
        let event = handle_key(&snap, key(KeyCode::Char(' ')), &mut list, &mut chrome);
        assert_eq!(event, Some(InputEvent::CycleSetting(SettingId::Permission)));
    }

    #[test]
    fn settings_search_space_does_not_cycle() {
        let snap = sample_snapshot();
        let mut list = ModalListState::new();
        list.search_active = true;
        let mut chrome = ModalWindowState::new();
        let event = handle_key(&snap, key(KeyCode::Char(' ')), &mut list, &mut chrome);
        assert_eq!(event, None);
        assert_eq!(list.query, " ");
    }

    #[test]
    fn settings_render_shows_group_and_value() {
        let lines = render_lines(&sample_snapshot(), 80);
        let text = lines.join("\n");
        assert!(text.contains("Agent"));
        assert!(text.contains("Permission mode"));
        assert!(text.contains("default"));
        assert!(text.contains("Theme"));
        assert!(text.contains("oscura"));
    }
}
