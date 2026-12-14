use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::{
    modal_hit, overlay_blocks_modified_char, paint_modal_header, paint_modal_leaf, OverlayCtx,
    SEARCH_MODAL_SHORTCUTS,
};
use crate::config::ThemePreference;
use crate::settings_menu::{description, group_of, rows, SettingId, SettingsSnapshot};
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_list::{
    backspace_query, detail_body_skip, detail_hides_title, dismiss_search, ensure_heights_visible,
    move_selection as move_list_selection, push_query_char, push_query_paste, retain_selection,
    scroll_expanded_detail, selected_row, set_fold, step_search_or_list, sync_selection,
    toggle_fold, visible_rows, ModalGroup, ModalLeaf, ModalListState, VisibleRow,
};
use crate::tui::modal_window::{
    modal_regions, modal_search_stack, paint_search_bar, paint_search_divider, render_modal_window,
    ModalListRowStyle, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::permission_label;
use crate::tui::wrap::wrap_display;
use crate::ui::InputEvent;

const SETTINGS_MODAL_SHORTCUTS: &[&str] = &["↑/↓ nav", "←/→ expand", "Enter cycle", "Esc close"];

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
        SettingId::Timestamps => "timestamps",
        SettingId::Theme => "theme",
        SettingId::WorktreeMode => "worktree-mode",
        SettingId::WorktreeCloneDeps => "worktree-clone-deps",
    }
}

fn id_from(item_id: &str) -> Option<SettingId> {
    Some(match item_id {
        "permission" => SettingId::Permission,
        "follow-up" => SettingId::FollowUp,
        "startup-model" => SettingId::StartupModel,
        "threshold" => SettingId::Threshold,
        "run-edit" => SettingId::RunEdit,
        "timestamps" => SettingId::Timestamps,
        "theme" => SettingId::Theme,
        "worktree-mode" => SettingId::WorktreeMode,
        "worktree-clone-deps" => SettingId::WorktreeCloneDeps,
        _ => return None,
    })
}

fn value_text(snapshot: &SettingsSnapshot, id: SettingId) -> String {
    match id {
        SettingId::Permission => {
            let mode = permission_label(
                snapshot.permission_bypass,
                snapshot.permission_accept_edits,
                snapshot.permission_auto,
            );
            if snapshot.permission_limited {
                format!("{mode} · limited")
            } else {
                mode.to_string()
            }
        }
        SettingId::FollowUp => snapshot.follow_up.as_str().to_string(),
        SettingId::StartupModel => snapshot.startup_model.clone(),
        SettingId::Threshold => {
            let threshold = snapshot.threshold;
            format!("{threshold}%")
        }
        SettingId::RunEdit => snapshot.run_edit.as_str().to_string(),
        SettingId::Timestamps => snapshot.show_timestamps.as_str().to_string(),
        SettingId::Theme => snapshot.theme.as_str().to_string(),
        SettingId::WorktreeMode => snapshot.worktree_mode.as_str().to_string(),
        SettingId::WorktreeCloneDeps => {
            if snapshot.worktree_clone_deps {
                "on".to_string()
            } else {
                "off".to_string()
            }
        }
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

fn selected_leaf_id(rows: &[VisibleRow], list: &ModalListState) -> Option<String> {
    match selected_row(rows, list) {
        Some(VisibleRow::Leaf { item_id, .. }) => Some(item_id.clone()),
        _ => None,
    }
}

fn leaf_expanded(list: &ModalListState, item_id: &str) -> bool {
    list.expanded.contains(item_id)
}

fn description_lines(text: &str, inner_w: usize) -> Vec<String> {
    if inner_w == 0 || text.is_empty() {
        return Vec::new();
    }
    let indent = 4.min(inner_w.saturating_sub(1));
    let wrap_w = inner_w.saturating_sub(indent).max(1);
    wrap_display(text, wrap_w)
        .into_iter()
        .map(|line| format!("{:indent$}{line}", "", indent = indent))
        .collect()
}

fn row_extra_lines(list: &ModalListState, row: &VisibleRow, inner_w: usize) -> usize {
    let VisibleRow::Leaf { item_id, .. } = row else {
        return 0;
    };
    if !leaf_expanded(list, item_id) {
        return 0;
    }
    let Some(id) = id_from(item_id) else {
        return 0;
    };
    description_lines(description(id), inner_w).len()
}

fn row_visual_height(row: &VisibleRow, list: &ModalListState, inner_w: usize) -> usize {
    1 + row_extra_lines(list, row, inner_w)
}

fn visual_offset(
    rows: &[VisibleRow],
    list: &ModalListState,
    inner_w: usize,
    from: usize,
    index: usize,
) -> usize {
    let end = index.min(rows.len());
    if end <= from {
        return 0;
    }
    rows[from..end]
        .iter()
        .map(|row| row_visual_height(row, list, inner_w))
        .sum()
}

fn visual_len(rows: &[VisibleRow], list: &ModalListState, inner_w: usize) -> usize {
    visual_offset(rows, list, inner_w, 0, rows.len())
}

fn content_width(
    list_w: usize,
    rows: &[VisibleRow],
    list: &ModalListState,
    view_rows: usize,
) -> usize {
    if list_w == 0 {
        return 0;
    }
    if visual_len(rows, list, list_w) > view_rows && list_w > 1 {
        list_w - 1
    } else {
        list_w
    }
}

fn ensure_settings_visible(
    state: &mut ModalListState,
    rows: &[VisibleRow],
    inner_w: usize,
    view_rows: usize,
) {
    let heights: Vec<usize> = rows
        .iter()
        .map(|row| row_visual_height(row, state, inner_w))
        .collect();
    ensure_heights_visible(state, &heights, view_rows);
}

pub(crate) fn scroll_details(
    snapshot: &SettingsSnapshot,
    modal_list: &mut ModalListState,
    delta: i32,
    ctx: OverlayCtx<'_>,
) -> bool {
    if modal_list.search_active {
        return false;
    }
    let prep = prepare_settings(snapshot);
    let groups = settings_groups(&prep);
    let rows = visible_rows(&groups, modal_list);
    let (list_w, view_rows) = list_metrics(ctx.width, ctx.height, false);
    let inner_w = content_width(list_w, &rows, modal_list, view_rows);
    let extra = selected_row(&rows, modal_list)
        .map(|row| row_extra_lines(modal_list, row, inner_w))
        .unwrap_or(0);
    scroll_expanded_detail(&mut modal_list.detail_scroll, extra, view_rows, delta)
}

fn pin_settings(modal_list: &mut ModalListState, rows: &[VisibleRow], term_w: u16, term_h: u16) {
    let (list_w, view_rows) = list_metrics(term_w, term_h, modal_list.search_active);
    let inner_w = content_width(list_w, rows, modal_list, view_rows);
    ensure_settings_visible(modal_list, rows, inner_w, view_rows);
}

fn paint_settings_row(
    theme: ThemePreference,
    snapshot: &SettingsSnapshot,
    row: &VisibleRow,
    selected: bool,
    expanded: bool,
    width: usize,
    query: &str,
) -> Line<'static> {
    match row {
        VisibleRow::Header {
            group_id,
            count,
            collapsed,
        } => paint_modal_header(
            theme,
            &format!("{group_id} ({count})"),
            *collapsed,
            selected,
            width,
            query,
        ),
        VisibleRow::Leaf { item_id, .. } => {
            let Some((label, id)) = find_leaf(item_id) else {
                return paint_modal_leaf(
                    theme,
                    (item_id, ""),
                    selected,
                    width,
                    None,
                    ModalListRowStyle::default(),
                    query,
                );
            };
            let value = value_text(snapshot, id);
            paint_modal_leaf(
                theme,
                (label, &value),
                selected,
                width,
                Some(!expanded),
                ModalListRowStyle::default(),
                query,
            )
        }
    }
}

fn paint_description_line(theme: ThemePreference, text: &str) -> Line<'static> {
    Line::from(Span::styled(
        text.to_string(),
        Style::default().fg(rgb(theme.colors().dim)),
    ))
}

fn list_metrics(width: u16, height: u16, search_active: bool) -> (usize, usize) {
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
        .map(|(_, _, list)| (list.width as usize, list.height as usize))
        .unwrap_or((1, 1))
}

pub(crate) fn list_view_rows(width: u16, height: u16, search_active: bool) -> usize {
    list_metrics(width, height, search_active).1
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
    modal_list.detail_scroll = 0;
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
                pin_settings(modal_list, &old, width, height);
            }
        }
        KeyCode::Down => {
            if step_search_or_list(modal_list, &old, 1) {
                pin_settings(modal_list, &old, width, height);
            }
        }
        KeyCode::PageUp => {
            modal_list.search_active = false;
            move_list_selection(modal_list, &old, -(list_view_rows.max(1) as i32));
            pin_settings(modal_list, &old, width, height);
        }
        KeyCode::PageDown => {
            modal_list.search_active = false;
            move_list_selection(modal_list, &old, list_view_rows.max(1) as i32);
            pin_settings(modal_list, &old, width, height);
        }
        KeyCode::Left | KeyCode::Char('h' | 'H') => {
            if modal_list.search_active {
                if let KeyCode::Char(ch) = key.code {
                    push_query_char(modal_list, ch);
                    query_changed = true;
                }
            } else if selected_row(&old, modal_list).is_some_and(VisibleRow::is_header) {
                if let Some(id) =
                    selected_row(&old, modal_list).map(|row| row.group_id().to_string())
                {
                    set_fold(modal_list, &id, true);
                    fold_changed = true;
                }
            } else if let Some(id) = selected_leaf_id(&old, modal_list) {
                if modal_list.expanded.remove(&id) {
                    fold_changed = true;
                }
            }
        }
        KeyCode::Right | KeyCode::Char('l' | 'L') => {
            if modal_list.search_active {
                if let KeyCode::Char(ch) = key.code {
                    push_query_char(modal_list, ch);
                    query_changed = true;
                }
            } else if selected_row(&old, modal_list).is_some_and(VisibleRow::is_header) {
                if let Some(id) =
                    selected_row(&old, modal_list).map(|row| row.group_id().to_string())
                {
                    set_fold(modal_list, &id, false);
                    fold_changed = true;
                }
            } else if let Some(id) = selected_leaf_id(&old, modal_list) {
                if modal_list.expanded.insert(id) {
                    fold_changed = true;
                }
            }
        }
        KeyCode::Enter => {
            if modal_list.search_active {
                let rows = visible_rows(&groups, modal_list);
                if let Some(index) = rows
                    .iter()
                    .position(|row| matches!(row, VisibleRow::Leaf { .. }))
                {
                    modal_list.search_active = false;
                    modal_list.selected = index;
                    pin_settings(modal_list, &rows, width, height);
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
            query_changed = dismiss_search(modal_list)?;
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
        pin_settings(modal_list, &new, width, height);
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
    pin_settings(modal_list, &rows, ctx.width, ctx.height);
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
    pin_settings(modal_list, &new, ctx.width, ctx.height);
}

pub(crate) fn render(
    theme: ThemePreference,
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
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    let Some(areas) = render_modal_window(theme, frame.buffer_mut(), area, chrome, &cfg) else {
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
    paint_search_bar(theme, frame, search, &list.query, list.search_active);
    paint_search_divider(theme, frame.buffer_mut(), divider);
    let view_rows = list_area.height as usize;
    let list_w = list_area.width as usize;
    let inner_w = content_width(list_w, &rows, list, view_rows);
    ensure_settings_visible(list, &rows, inner_w, view_rows);
    let extra = selected_row(&rows, list)
        .map(|row| row_extra_lines(list, row, inner_w))
        .unwrap_or(0);
    list.detail_scroll = list
        .detail_scroll
        .min((1 + extra).saturating_sub(view_rows.max(1)));
    let visual_n = visual_len(&rows, list, inner_w);
    let thumb = scrollbar_thumb(
        visual_offset(&rows, list, inner_w, 0, list.scroll) + list.detail_scroll,
        visual_n,
        view_rows,
    );
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "No matches",
                ratatui::style::Style::default().fg(rgb(theme.colors().dim)),
            )),
            list_area,
        );
        return;
    }
    let start = list.scroll.min(rows.len().saturating_sub(1));
    let mut visual = 0usize;
    let mut idx = start;
    while idx < rows.len() && visual < view_rows {
        let row = &rows[idx];
        let selected = !list.search_active && idx == list.selected;
        let expanded = match row {
            VisibleRow::Leaf { item_id, .. } => leaf_expanded(list, item_id),
            VisibleRow::Header { .. } => false,
        };
        let hide_title = detail_hides_title(selected, view_rows, list.detail_scroll);
        if !hide_title {
            let line = paint_settings_row(
                theme,
                snapshot,
                row,
                selected,
                expanded,
                inner_w,
                &list.query,
            );
            let row_rect = Rect {
                x: list_area.x,
                y: list_area.y.saturating_add(visual as u16),
                width: list_area.width,
                height: 1,
            };
            hits.push(modal_hit(idx, row_rect, row));
            frame.render_widget(Paragraph::new(line), row_rect);
            visual = visual.saturating_add(1);
        }
        if let VisibleRow::Leaf { item_id, .. } = row {
            if expanded {
                if let Some(id) = id_from(item_id) {
                    let skip = detail_body_skip(selected, view_rows, list.detail_scroll);
                    for text in description_lines(description(id), inner_w)
                        .into_iter()
                        .skip(skip)
                    {
                        if visual >= view_rows {
                            break;
                        }
                        let desc_rect = Rect {
                            x: list_area.x,
                            y: list_area.y.saturating_add(visual as u16),
                            width: list_area.width,
                            height: 1,
                        };
                        frame.render_widget(
                            Paragraph::new(paint_description_line(theme, &text)),
                            desc_rect,
                        );
                        visual = visual.saturating_add(1);
                    }
                }
            }
        }
        idx = idx.saturating_add(1);
    }
    if let Some(thumb) = thumb {
        paint_overlay_scrollbar(theme, frame, list_area, thumb);
    }
}

#[cfg(test)]
pub(crate) fn sample_snapshot() -> SettingsSnapshot {
    SettingsSnapshot {
        permission_bypass: false,
        permission_accept_edits: false,
        permission_auto: false,
        permission_limited: false,
        follow_up: crate::config::FollowUpBehavior::Queue,
        startup_model: "gpt-5".into(),
        startup_choices: vec!["gpt-5".into(), "gpt-5-mini".into()],
        threshold: 85,
        run_edit: crate::config::RunEditCards::Expanded,
        show_timestamps: crate::config::ShowTimestamps::On,
        theme: crate::config::ThemePreference::Oscura,
        worktree_mode: crate::config::WorktreePreference::Ask,
        worktree_clone_deps: true,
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
            paint_settings_row(snapshot.theme, snapshot, row, false, false, width, "")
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
    fn theme_row_shows_the_selected_palette_after_each_cycle() {
        let mut snapshot = sample_snapshot();
        for name in ["terminal", "paper", "neon-pink", "kitty-pink", "oscura"] {
            snapshot = crate::settings_menu::cycle(&snapshot, SettingId::Theme);
            let lines = render_lines(&snapshot, 80);
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("Theme") && line.contains(name)),
                "{lines:?}"
            );
        }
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

    fn visual_text(snapshot: &SettingsSnapshot, list: &ModalListState, width: usize) -> String {
        let prep = prepare_settings(snapshot);
        let groups = settings_groups(&prep);
        let rows = visible_rows(&groups, list);
        let mut lines = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let expanded = match row {
                VisibleRow::Leaf { item_id, .. } => leaf_expanded(list, item_id),
                VisibleRow::Header { .. } => false,
            };
            lines.push(
                paint_settings_row(
                    snapshot.theme,
                    snapshot,
                    row,
                    index == list.selected,
                    expanded,
                    width,
                    &list.query,
                )
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            );
            if let VisibleRow::Leaf { item_id, .. } = row {
                if expanded {
                    if let Some(id) = id_from(item_id) {
                        lines.extend(description_lines(description(id), width));
                    }
                }
            }
        }
        lines.join("\n")
    }

    #[test]
    fn settings_right_expands_the_focused_row_and_left_collapses_it() {
        let snap = sample_snapshot();
        let mut list = ModalListState::new();
        let mut chrome = ModalWindowState::new();
        assert_eq!(
            handle_key(&snap, key(KeyCode::Right), &mut list, &mut chrome),
            None
        );
        assert!(list.expanded.contains("permission"));
        let text = visual_text(&snap, &list, 80);
        assert!(text.contains("This session only"), "{text}");
        assert!(text.contains("\u{2304}"), "{text}");
        handle_key(&snap, key(KeyCode::Right), &mut list, &mut chrome);
        assert!(list.expanded.contains("permission"));
        let event = handle_key(&snap, key(KeyCode::Enter), &mut list, &mut chrome);
        assert_eq!(event, Some(InputEvent::CycleSetting(SettingId::Permission)));
        assert!(list.expanded.contains("permission"));
        handle_key(&snap, key(KeyCode::Left), &mut list, &mut chrome);
        assert!(!list.expanded.contains("permission"));
        assert!(!visual_text(&snap, &list, 80).contains("This session only"));
    }

    #[test]
    fn settings_right_expands_startup_model_not_its_siblings() {
        let snap = sample_snapshot();
        let mut list = ModalListState::new();
        let mut chrome = ModalWindowState::new();
        for _ in 0..3 {
            handle_key(&snap, key(KeyCode::Down), &mut list, &mut chrome);
        }
        handle_key(&snap, key(KeyCode::Right), &mut list, &mut chrome);
        assert!(
            list.expanded.contains("startup-model"),
            "{:?}",
            list.expanded
        );
        assert!(!list.expanded.contains("permission"));
        let text = visual_text(&snap, &list, 80);
        assert!(text.contains("Does not change this session"), "{text}");
        assert!(!text.contains("This session only"), "{text}");
    }

    #[test]
    fn settings_header_arrows_still_fold_the_group() {
        let snap = sample_snapshot();
        let mut list = ModalListState::new();
        let mut chrome = ModalWindowState::new();
        handle_key(&snap, key(KeyCode::Up), &mut list, &mut chrome);
        handle_key(&snap, key(KeyCode::Left), &mut list, &mut chrome);
        assert!(list.collapsed.contains("Agent"));
        handle_key(&snap, key(KeyCode::Right), &mut list, &mut chrome);
        assert!(!list.collapsed.contains("Agent"));
    }

    #[test]
    fn settings_search_l_types_instead_of_expanding() {
        let snap = sample_snapshot();
        let mut list = ModalListState::new();
        list.search_active = true;
        let mut chrome = ModalWindowState::new();
        handle_key(&snap, key(KeyCode::Char('l')), &mut list, &mut chrome);
        assert_eq!(list.query, "l");
        assert!(list.expanded.is_empty());
    }
}
