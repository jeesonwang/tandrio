use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::{
    modal_hit, overlay_blocks_modified_char, paint_modal_header, paint_modal_leaf, OverlayCtx,
    SEARCH_MODAL_SHORTCUTS,
};
use crate::config::ThemePreference;
use crate::settings_menu::{
    description, group_of, rows, SettingChoice, SettingId, SettingsSnapshot,
};
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_list::{
    backspace_query, detail_body_skip, detail_hides_title, dismiss_search, ensure_heights_visible,
    move_selection as move_list_selection, push_query_char, push_query_paste, retain_selection,
    scroll_expanded_detail, selected_row, set_fold, step_search_or_list, sync_selection,
    toggle_fold, visible_rows, ModalGroup, ModalLeaf, ModalListState, VisibleRow,
};
use crate::tui::modal_window::{
    modal_regions, modal_search_stack, paint_list_search, paint_search_divider,
    render_modal_window, ModalListRowStyle, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::permission_label;
use crate::tui::wrap::wrap_display;
use crate::ui::InputEvent;

const SETTINGS_MODAL_SHORTCUTS: &[&str] =
    &["↑/↓ select", "←/→ details", "Enter choose", "Esc close"];

struct SettingsLeafPrep {
    id: &'static str,
    search: String,
}

struct SettingsGroupPrep {
    label: String,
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
            if snapshot.permission_limited() {
                format!("{mode} · limited")
            } else {
                mode.to_string()
            }
        }
        SettingId::FollowUp => snapshot.follow_up.as_str().to_string(),
        SettingId::StartupModel => snapshot.startup_model.label(),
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
                label: group_label.to_string(),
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
                search: format!("{group_label} {label} {value} {}", description(*id)),
            });
    }
    SettingsPrep { groups }
}

fn settings_groups(prep: &SettingsPrep) -> Vec<ModalGroup<'_>> {
    prep.groups
        .iter()
        .map(|group| ModalGroup {
            id: group.label.as_str(),
            label: group.label.as_str(),
            items: group
                .leaves
                .iter()
                .map(|leaf| ModalLeaf {
                    id: leaf.id,
                    search_text: &leaf.search,
                })
                .collect(),
        })
        .collect()
}

pub(crate) fn refresh_selection(
    old: &SettingsSnapshot,
    new: &SettingsSnapshot,
    list: &mut ModalListState,
) {
    if old.startup_choices != new.startup_choices {
        list.settings_catalog_paint = CatalogPaint::Pending;
    }
    if let Some(picker) = list.setting_picker.as_mut() {
        picker.refresh(old, new);
    }
    if list.query.is_empty() || list.fresh {
        return;
    }
    let after = visible_rows(&settings_groups(&prepare_settings(new)), list);
    if let Some(picker) = &list.setting_picker {
        // A value-based filter can hide the parent and match it again on a later apply.
        let parent = after.iter().position(
            |row| matches!(row, VisibleRow::Leaf { item_id, .. } if item_id == leaf_id(picker.id)),
        );
        list.selected = parent.unwrap_or(0);
        list.search_active = parent.is_none();
    } else {
        let before = visible_rows(&settings_groups(&prepare_settings(old)), list);
        if before != after {
            list.settings_parent_presented_at = None;
        }
        let previous = selected_leaf_id(&before, list);
        retain_selection(list, &before, &after);
        if previous.is_none() || previous == selected_leaf_id(&after, list) {
            return;
        }
        list.search_active = true;
    }
    if list.search_active {
        list.detail_scroll = 0;
        list.scroll = 0;
    }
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

fn setting_details(snapshot: &SettingsSnapshot, id: SettingId, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    if id == SettingId::Permission && snapshot.permission_limited() {
        let requested = permission_label(
            snapshot.permission_bypass,
            snapshot.permission_accept_edits,
            snapshot.permission_auto,
        );
        lines.extend(description_lines(
            &format!("Active: default · Requested: {requested} · Limited by workspace trust"),
            width,
        ));
    } else if id == SettingId::StartupModel {
        lines.extend(description_lines(&snapshot.startup_model.label(), width));
    }
    lines.extend(description_lines(description(id), width));
    lines
}

fn layout_rows(
    snapshot: &SettingsSnapshot,
    rows: &[VisibleRow],
    list: &ModalListState,
    width: usize,
    visible: usize,
) -> (usize, Vec<usize>) {
    let measure = |width| {
        rows.iter()
            .map(|row| {
                let VisibleRow::Leaf { item_id, .. } = row else {
                    return 1;
                };
                if !leaf_expanded(list, item_id) {
                    return 1;
                }
                1 + id_from(item_id)
                    .map(|id| setting_details(snapshot, id, width).len())
                    .unwrap_or(0)
            })
            .collect::<Vec<_>>()
    };
    let heights = measure(width);
    if width > 1 && heights.iter().sum::<usize>() > visible {
        (width - 1, measure(width - 1))
    } else {
        (width, heights)
    }
}

pub(crate) fn scroll_details(
    snapshot: &SettingsSnapshot,
    modal_list: &mut ModalListState,
    delta: i32,
    ctx: OverlayCtx<'_>,
) -> bool {
    if modal_list.search_active || modal_list.setting_picker.is_some() {
        return false;
    }
    let prep = prepare_settings(snapshot);
    let groups = settings_groups(&prep);
    let rows = visible_rows(&groups, modal_list);
    let (list_w, view_rows) = list_metrics(ctx.width, ctx.height, false);
    let (_, heights) = layout_rows(snapshot, &rows, modal_list, list_w, view_rows);
    let extra = heights.get(modal_list.selected).copied().unwrap_or(1) - 1;
    scroll_expanded_detail(&mut modal_list.detail_scroll, extra, view_rows, delta)
}

fn pin_settings(
    snapshot: &SettingsSnapshot,
    modal_list: &mut ModalListState,
    rows: &[VisibleRow],
    term_w: u16,
    term_h: u16,
) {
    let (list_w, view_rows) = list_metrics(term_w, term_h, modal_list.search_active);
    let (_, heights) = layout_rows(snapshot, rows, modal_list, list_w, view_rows);
    ensure_heights_visible(modal_list, &heights, view_rows);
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
            let mut value = value_text(snapshot, id);
            if id == SettingId::Permission && snapshot.permission_limited() {
                let available = width.saturating_sub(5) / 2;
                if available < "limited".len() {
                    return paint_modal_leaf(
                        theme,
                        ("limited", ""),
                        selected,
                        width,
                        expanded.then_some(false),
                        Default::default(),
                        query,
                    );
                }
                if available < value.chars().count() {
                    value = if available >= "default · limited".chars().count() {
                        "default · limited"
                    } else {
                        "limited"
                    }
                    .into();
                }
            }
            paint_modal_leaf(
                theme,
                (label, &value),
                selected,
                width,
                expanded.then_some(false),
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

fn choice_label(choice: &SettingChoice) -> String {
    match choice {
        SettingChoice::Permission(mode) => mode.as_slash_str().into(),
        SettingChoice::StartupModel(model) => model.label(),
        SettingChoice::Theme(value) => value.as_str().into(),
        SettingChoice::Threshold(value) => format!("{value}%"),
        SettingChoice::FollowUp(value) => value.as_str().into(),
        SettingChoice::RunEdit(value) => value.as_str().into(),
        SettingChoice::WorktreeMode(value) => value.as_str().into(),
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum CatalogPaint {
    #[default]
    Original,
    Pending,
    Presented(std::time::Instant),
}

impl ModalListState {
    fn startup_picker_open(&self) -> bool {
        self.setting_picker
            .as_ref()
            .is_some_and(|picker| picker.id == SettingId::StartupModel)
    }

    pub(crate) fn note_picker_painted(&mut self) {
        if self.startup_picker_open()
            && matches!(self.settings_catalog_paint, CatalogPaint::Pending)
        {
            self.settings_catalog_paint = CatalogPaint::Presented(std::time::Instant::now());
        }
    }

    pub(crate) fn accepts_catalog_input(&self, captured_at: std::time::Instant) -> bool {
        // A parent or sibling frame cannot present the new startup options.
        if !self.startup_picker_open() {
            return true;
        }
        match self.settings_catalog_paint {
            CatalogPaint::Original => true,
            CatalogPaint::Pending => false,
            CatalogPaint::Presented(at) => captured_at >= at,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SettingPicker {
    id: SettingId,
    selected: Option<usize>,
    /// Mouse coordinates are valid only for the choices the user actually saw.
    pub(crate) rows_presented_at: Option<std::time::Instant>,
    permission_rows: super::permissions::PermissionRows,
    choices: Vec<SettingChoice>,
    labels: Vec<String>,
    matches: Vec<usize>,
    current: Option<usize>,
    input: String,
    detail: Option<usize>,
}

impl SettingPicker {
    fn new(snapshot: &SettingsSnapshot, id: SettingId) -> Self {
        let choices = SettingChoice::options(id, snapshot);
        let active = SettingChoice::current(id, snapshot);
        let current = choices.iter().position(|c| Some(c) == active.as_ref());
        let mut labels: Vec<_> = choices.iter().map(choice_label).collect();
        // A missing bare ID is pinned ahead of the catalog. It can look
        // exactly like the label of a model on a named provider.
        if matches!(choices.first(), Some(SettingChoice::StartupModel(model)) if model.provider.is_none())
        {
            if let Some((first, rest)) = labels.split_first_mut() {
                if rest.contains(first) {
                    first.push_str(" (no provider)");
                }
            }
        }
        let matches = (0..choices.len()).collect();
        Self {
            id,
            selected: current.or((!choices.is_empty()).then_some(0)),
            rows_presented_at: None,
            permission_rows: Default::default(),
            choices,
            labels,
            matches,
            current,
            input: String::new(),
            detail: None,
        }
    }

    pub(crate) fn note_permission_frame(&mut self, hits: &[(usize, Rect, Option<String>)]) {
        if self.id == SettingId::Permission {
            self.permission_rows.note_frame(
                hits.iter()
                    .filter_map(|(index, area, _)| (!area.is_empty()).then_some(*index)),
            );
        }
    }

    pub(crate) fn stale_permission_confirmation(
        &self,
        key: KeyCode,
        captured_at: std::time::Instant,
    ) -> bool {
        self.id == SettingId::Permission
            && matches!(key, KeyCode::Enter | KeyCode::Char(' '))
            && !self
                .selected
                .is_some_and(|index| self.permission_rows.accepts(index, captured_at))
    }

    fn refresh(&mut self, old: &SettingsSnapshot, new: &SettingsSnapshot) {
        if self.id == SettingId::StartupModel && old.startup_choices != new.startup_choices {
            let mut updated = Self::new(new, self.id);
            updated.input = std::mem::take(&mut self.input);
            updated.filter();
            // A removed model must not redirect the next Enter to its replacement.
            updated.selected = self.selected.and_then(|i| {
                let selected = self.choices.get(i)?;
                updated.choices.iter().position(|choice| choice == selected)
            });
            if updated.selected.is_some() {
                updated.detail = self.detail;
            }
            *self = updated;
        } else if self.id == SettingId::Threshold && old.threshold != new.threshold {
            // Custom values are part of the options only while they are current.
            let mut updated = Self::new(new, self.id);
            if self.threshold() != Some(new.threshold) {
                updated.input = std::mem::take(&mut self.input);
            }
            *self = updated;
        } else {
            let active = SettingChoice::current(self.id, new);
            let current = self.choices.iter().position(|c| Some(c) == active.as_ref());
            // Follow an external change only if the cursor still rests on the old value.
            if self.selected == self.current && self.input.is_empty() && self.detail.is_none() {
                self.selected = current;
            }
            self.current = current;
        }
    }

    pub(crate) fn preview_theme(&self) -> Option<ThemePreference> {
        match self.choices.get(self.selected?)? {
            SettingChoice::Theme(theme) => Some(*theme),
            _ => None,
        }
    }

    pub(crate) fn active_editor(&self) -> Option<(&'static str, &str)> {
        if self.detail.is_some() {
            return None;
        }
        match self.id {
            SettingId::StartupModel => Some(("Search", &self.input)),
            SettingId::Threshold => Some(("Threshold", &self.input)),
            _ => None,
        }
    }

    fn filter(&mut self) {
        self.rows_presented_at = None;
        let query = self.input.to_lowercase();
        self.matches = self
            .labels
            .iter()
            .enumerate()
            .filter_map(|(i, label)| label.to_lowercase().contains(&query).then_some(i))
            .collect();
        if !self.selected.is_some_and(|i| self.matches.contains(&i)) {
            self.selected = self.matches.first().copied();
        }
    }

    fn type_text(&mut self, text: impl IntoIterator<Item = char>) {
        if self.detail.is_some() {
            return;
        }
        match self.id {
            SettingId::StartupModel => {
                self.input
                    .extend(text.into_iter().filter(|ch| !ch.is_control()));
                self.filter();
            }
            SettingId::Threshold => {
                // Reject malformed pasted values as a whole rather than extracting digits.
                self.input.extend(
                    text.into_iter()
                        .take(4usize.saturating_sub(self.input.chars().count())),
                );
            }
            _ => {}
        }
    }

    pub(crate) fn click_row(&mut self, index: usize) {
        if !self.matches.contains(&index) {
            return;
        }
        self.selected = Some(index);
        if self.id == SettingId::Threshold {
            self.input.clear();
        }
    }

    fn threshold(&self) -> Option<u8> {
        if self.input.len() > 3 || !self.input.bytes().all(|ch| ch.is_ascii_digit()) {
            return None;
        }
        self.input.parse().ok().filter(|v| (1..=100).contains(v))
    }

    fn step(&mut self, delta: isize) {
        if let Some(scroll) = &mut self.detail {
            *scroll = scroll.saturating_add_signed(delta);
            return;
        }
        if self.id == SettingId::Threshold {
            self.input.clear();
        }
        let Some(last) = self.matches.len().checked_sub(1) else {
            return;
        };
        let pos = self.matches.iter().position(|&i| Some(i) == self.selected);
        let next = match pos {
            Some(pos) => pos.saturating_add_signed(delta).min(last),
            // With no selection, count from just outside the list in either direction.
            None if delta < 0 => self.matches.len().saturating_add_signed(delta),
            None => (delta as usize).saturating_sub(1).min(last),
        };
        self.selected = Some(self.matches[next]);
    }
}

fn open_choice(
    snapshot: &SettingsSnapshot,
    list: &mut ModalListState,
    id: SettingId,
) -> Option<InputEvent> {
    if matches!(id, SettingId::Timestamps | SettingId::WorktreeCloneDeps) {
        return Some(InputEvent::CycleSetting(id));
    }
    list.settings_parent_presented_at = None;
    list.setting_picker = Some(Box::new(SettingPicker::new(snapshot, id)));
    None
}

fn picker_key(list: &mut ModalListState, key: KeyCode, page: usize) -> Option<InputEvent> {
    let picker = list.setting_picker.as_mut()?;
    let page = page.max(1) as isize;
    match key {
        KeyCode::Up => picker.step(-1),
        KeyCode::Down => picker.step(1),
        KeyCode::PageUp => picker.step(-page),
        KeyCode::PageDown => picker.step(page),
        KeyCode::Home => picker.step(-isize::MAX),
        KeyCode::End => picker.step(isize::MAX),
        KeyCode::Left | KeyCode::Esc if picker.detail.is_some() => {
            picker.rows_presented_at = None;
            picker.detail = None;
        }
        _ if picker.detail.is_some() => {}
        KeyCode::Right if picker.id == SettingId::StartupModel && picker.selected.is_some() => {
            picker.rows_presented_at = None;
            picker.detail = Some(0);
        }
        KeyCode::Backspace | KeyCode::Esc if !picker.input.is_empty() => {
            if key == KeyCode::Esc {
                picker.input.clear();
            } else {
                picker.input.pop();
            }
            if picker.id == SettingId::StartupModel {
                picker.filter();
            }
        }
        KeyCode::Char(' ') if picker.id == SettingId::StartupModel => picker.type_text([' ']),
        KeyCode::Esc | KeyCode::Left => list.setting_picker = None,
        KeyCode::Enter | KeyCode::Char(' ') => {
            let value = if picker.id == SettingId::Threshold && !picker.input.is_empty() {
                SettingChoice::Threshold(picker.threshold()?)
            } else {
                picker.choices.get(picker.selected?)?.clone()
            };
            if picker.current.and_then(|i| picker.choices.get(i)) != Some(&value) {
                return Some(InputEvent::SelectSetting(value));
            }
            if picker.id == SettingId::Threshold {
                picker.input.clear();
                picker.selected = picker.current;
            }
        }
        KeyCode::Char('/') if picker.id == SettingId::StartupModel && picker.input.is_empty() => {}
        KeyCode::Char(ch) => picker.type_text([ch]),
        _ => {}
    }
    None
}

pub(crate) fn handle_key_at(
    snapshot: &SettingsSnapshot,
    key: KeyEvent,
    modal_list: &mut ModalListState,
    modal_chrome: &mut ModalWindowState,
    width: u16,
    height: u16,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    if modal_list.setting_picker.is_some() {
        let page = modal_chrome
            .picker_viewport
            .map_or(height.saturating_sub(7), |area| area.height);
        return picker_key(modal_list, key.code, page as usize);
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
                pin_settings(snapshot, modal_list, &old, width, height);
            }
        }
        KeyCode::Down => {
            if step_search_or_list(modal_list, &old, 1) {
                pin_settings(snapshot, modal_list, &old, width, height);
            }
        }
        KeyCode::PageUp => {
            modal_list.search_active = false;
            move_list_selection(modal_list, &old, -(list_view_rows.max(1) as i32));
            pin_settings(snapshot, modal_list, &old, width, height);
        }
        KeyCode::PageDown => {
            modal_list.search_active = false;
            move_list_selection(modal_list, &old, list_view_rows.max(1) as i32);
            pin_settings(snapshot, modal_list, &old, width, height);
        }
        KeyCode::Left => {
            if !modal_list.search_active {
                if selected_row(&old, modal_list).is_some_and(VisibleRow::is_header) {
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
        }
        KeyCode::Right => {
            if !modal_list.search_active {
                if selected_row(&old, modal_list).is_some_and(VisibleRow::is_header) {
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
                    pin_settings(snapshot, modal_list, &rows, width, height);
                }
            } else if let Some(VisibleRow::Header { group_id, .. }) = selected_row(&old, modal_list)
            {
                toggle_fold(modal_list, group_id);
                fold_changed = true;
            } else if let Some(VisibleRow::Leaf { item_id, .. }) = selected_row(&old, modal_list) {
                if let Some(id) = id_from(item_id) {
                    return open_choice(snapshot, modal_list, id);
                }
            }
        }
        KeyCode::Char(' ') => {
            if modal_list.search_active {
                push_query_char(modal_list, ' ');
                query_changed = true;
            } else if let Some(VisibleRow::Leaf { item_id, .. }) = selected_row(&old, modal_list) {
                if let Some(id) = id_from(item_id) {
                    return open_choice(snapshot, modal_list, id);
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
        modal_list.settings_parent_presented_at = None;
        let new = visible_rows(&groups, modal_list);
        retain_selection(modal_list, &old, &new);
        pin_settings(snapshot, modal_list, &new, width, height);
    }
    None
}

pub(crate) fn move_selection(
    snapshot: &SettingsSnapshot,
    delta: i32,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    if let Some(picker) = modal_list.setting_picker.as_mut() {
        picker.step(delta as isize);
        return;
    }
    let prep = prepare_settings(snapshot);
    let groups = settings_groups(&prep);
    let rows = visible_rows(&groups, modal_list);
    sync_selection(modal_list, &rows);
    step_search_or_list(modal_list, &rows, delta);
    pin_settings(snapshot, modal_list, &rows, ctx.width, ctx.height);
}

pub(crate) fn push_query_chars(
    snapshot: &SettingsSnapshot,
    chars: impl IntoIterator<Item = char>,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    if let Some(picker) = modal_list.setting_picker.as_mut() {
        picker.type_text(chars);
        return;
    }
    let prep = prepare_settings(snapshot);
    let groups = settings_groups(&prep);
    let old = visible_rows(&groups, modal_list);
    push_query_paste(modal_list, chars);
    modal_list.settings_parent_presented_at = None;
    let new = visible_rows(&groups, modal_list);
    retain_selection(modal_list, &old, &new);
    pin_settings(snapshot, modal_list, &new, ctx.width, ctx.height);
}

fn paint_theme_preview(theme: ThemePreference, frame: &mut Frame<'_>, area: Rect) {
    // The modal has an opaque background even when the transcript uses the
    // terminal's own colors. Explicitly reset both colors for that preview.
    let paint = crate::tui::theme_paint(theme);
    let style = Style::default()
        .fg(paint.body_fg.map_or(Color::Reset, rgb))
        .bg(paint.screen_bg.map_or(Color::Reset, rgb));
    frame.render_widget(Paragraph::new("Sample text").centered().style(style), area);
}

fn render_picker(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    picker: &mut SettingPicker,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    snapshot: &SettingsSnapshot,
) {
    let label = find_leaf(leaf_id(picker.id))
        .map(|r| r.0)
        .unwrap_or("Setting");
    let escape = if picker.input.is_empty() {
        "Esc back"
    } else {
        "Esc clear"
    };
    let shortcuts: &[&str] = if picker.detail.is_some() {
        &["↑/↓ scroll", "←/Esc back"]
    } else if picker.id == SettingId::StartupModel {
        if picker.matches.is_empty() {
            &[escape]
        } else if picker.selected.is_none() {
            &["↑/↓ select", escape]
        } else {
            &["↑/↓ select", "→ details", "Enter apply", escape]
        }
    } else if picker.id == SettingId::Theme {
        &["↑/↓ preview", "Enter apply", "Esc back"]
    } else if !picker.input.is_empty() && picker.threshold().is_none() {
        &["Backspace edit", "Esc clear"]
    } else if !picker.input.is_empty() {
        &["Enter apply", "Esc clear"]
    } else {
        &["↑/↓ select", "Enter apply", "Esc back"]
    };
    let cfg = ModalWindowConfig {
        title: &format!("Settings · {label}"),
        shortcuts,
        sizing: ModalSizing::large(),
    };
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    let Some(areas) = render_modal_window(theme, frame.buffer_mut(), area, chrome, &cfg) else {
        return;
    };
    chrome.search_bar_rect = None;
    let mut body = areas.content;
    if let Some(scroll) = &mut picker.detail {
        let Some(label) = picker.selected.and_then(|i| picker.labels.get(i)) else {
            return;
        };
        let lines = wrap_display(label, body.width.saturating_sub(1).max(1) as usize)
            .into_iter()
            .map(Line::from)
            .collect();
        chrome.picker_viewport = Some(body);
        crate::tui::modal_window::paint_details(theme, frame, body, scroll, lines);
        return;
    }
    let typing = picker.id == SettingId::Threshold && !picker.input.is_empty();
    if matches!(picker.id, SettingId::StartupModel | SettingId::Threshold)
        && (body.height > 1 || typing)
    {
        let hint = match (picker.id, picker.input.is_empty()) {
            (SettingId::StartupModel, true) => "Type to search".into(),
            (SettingId::StartupModel, false) => format!("Search: {}", picker.input),
            (_, true) => "Type 1–100%".into(),
            _ if picker.threshold().is_none() => "Use 1–100".to_owned(),
            _ => format!("{}%", picker.input),
        };
        let color = if typing {
            theme.colors().accent_primary
        } else {
            theme.colors().muted
        };
        frame.render_widget(
            Line::styled(hint, Style::default().fg(rgb(color))),
            Rect::new(body.x, body.y, body.width, 1),
        );
        body.y += 1;
        body.height = body.height.saturating_sub(1);
    }
    // Keep the preview out of both the paging viewport and the mouse targets.
    let preview = if picker.id == SettingId::Theme && body.height > 1 {
        body.height = (body.height - 1).min(picker.matches.len() as u16);
        Some(Rect::new(body.x, body.bottom(), body.width, 1))
    } else {
        None
    };
    chrome.picker_viewport = Some(body);
    if picker.matches.is_empty() {
        let text = if picker.choices.is_empty() {
            "No models configured"
        } else {
            "No matches"
        };
        crate::tui::modal_window::render_centered_status(theme, frame.buffer_mut(), body, &[text]);
        return;
    }
    let permissions = if picker.id == SettingId::Permission {
        Some(super::permissions::PermissionsState::new(
            snapshot.workspace_trust,
            snapshot.permission_mode(),
        ))
    } else {
        None
    };
    crate::tui::modal_window::paint_picker_rows(
        theme,
        frame,
        body,
        hits,
        &picker.matches,
        if typing { None } else { picker.selected },
        |i, width, selected| {
            if let Some(state) = &permissions {
                let mut line = super::permissions::row(theme, state, width.saturating_sub(2), i);
                line.spans
                    .insert(0, Span::raw(if selected { "› " } else { "  " }));
                if selected {
                    line = line.style(
                        Style::default()
                            .bg(rgb(theme.colors().select_bg))
                            .add_modifier(ratatui::style::Modifier::BOLD),
                    );
                }
                return line;
            }
            let marker = if picker.current == Some(i) {
                "✓ "
            } else {
                "  "
            };
            let label = format!(
                "{marker}{}",
                crate::tui::render::truncate_middle(&picker.labels[i], width.saturating_sub(5))
            );
            let detail = match &picker.choices[i] {
                // Leave room for the caret, checkmark and full theme name.
                SettingChoice::Theme(ThemePreference::Terminal) if width >= 24 => "native bg",
                SettingChoice::Theme(ThemePreference::Terminal) if width >= 21 => "native",
                SettingChoice::WorktreeMode(mode) => match mode {
                    crate::WorktreePreference::Ask => "Ask each time",
                    crate::WorktreePreference::Always => "New Git worktree",
                    crate::WorktreePreference::Never => "Current directory",
                },
                _ => "",
            };
            paint_modal_leaf(
                theme,
                (&label, detail),
                selected,
                width,
                None,
                Default::default(),
                "",
            )
        },
    );
    if let Some(area) = preview {
        // On short screens the saved choice can scroll out of the list.
        if picker
            .current
            .is_some_and(|current| !hits.iter().any(|(i, _, _)| *i == current))
        {
            let saved = format!("✓ {}", snapshot.theme.as_str());
            frame.render_widget(Line::from(saved).centered(), area);
        } else {
            paint_theme_preview(theme, frame, area);
        }
    }
}

pub(crate) fn render(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    list: &mut ModalListState,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    snapshot: &SettingsSnapshot,
) {
    if let Some(picker) = list.setting_picker.as_mut() {
        render_picker(theme, frame, chrome, picker, hits, snapshot);
        return;
    }
    let prep = prepare_settings(snapshot);
    let groups = settings_groups(&prep);
    let rows = visible_rows(&groups, list);
    sync_selection(list, &rows);
    let toggle = match selected_row(&rows, list) {
        Some(VisibleRow::Header { .. }) => true,
        Some(VisibleRow::Leaf { item_id, .. }) => matches!(
            id_from(item_id),
            Some(SettingId::Timestamps | SettingId::WorktreeCloneDeps)
        ),
        None => false,
    };
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    let all_shortcuts: &[&str] = if toggle {
        &["↑/↓ select", "←/→ details", "Enter toggle", "Esc close"]
    } else {
        SETTINGS_MODAL_SHORTCUTS
    };
    let (shortcuts, sizing) = super::grouped_list_footer(area, list, &rows, all_shortcuts, true);
    let cfg = ModalWindowConfig {
        title: "Settings",
        shortcuts: &shortcuts,
        sizing,
    };
    let Some(areas) = render_modal_window(theme, frame.buffer_mut(), area, chrome, &cfg) else {
        return;
    };
    let content = areas.content;
    if content.width == 0 || content.height == 0 {
        return;
    }
    let Some((search, divider, list_area)) = modal_search_stack(content, 0) else {
        return;
    };
    chrome.search_bar_rect = Some(search);
    paint_list_search(theme, frame, search, list, &rows, &groups);
    paint_search_divider(theme, frame.buffer_mut(), divider);
    let view_rows = list_area.height as usize;
    let list_w = list_area.width as usize;
    let (inner_w, heights) = layout_rows(snapshot, &rows, list, list_w, view_rows);
    ensure_heights_visible(list, &heights, view_rows);
    let height = heights.get(list.selected).copied().unwrap_or(0);
    list.detail_scroll = list.detail_scroll.min(height.saturating_sub(view_rows));
    let thumb = scrollbar_thumb(
        heights[..list.scroll.min(heights.len())]
            .iter()
            .sum::<usize>()
            + list.detail_scroll,
        heights.iter().sum(),
        view_rows,
    );
    if rows.is_empty() {
        crate::tui::modal_window::render_centered_status(
            theme,
            frame.buffer_mut(),
            list_area,
            &["No matches"],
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
                    for text in setting_details(snapshot, id, inner_w)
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
        workspace_trust: shell::WorkspaceTrust::Trusted,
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
    fn settings_search_selects_only_matching_leaves() {
        let snap = sample_snapshot();
        for (query, id) in [
            ("follow-up", SettingId::FollowUp),
            ("theme", SettingId::Theme),
            ("while a turn is running", SettingId::FollowUp),
        ] {
            let mut list = ModalListState::new();
            let mut chrome = ModalWindowState::new();
            list.search_active = true;
            list.query = query.to_owned();
            handle_key(&snap, key(KeyCode::Down), &mut list, &mut chrome);
            let rows = visible_rows(&settings_groups(&prepare_settings(&snap)), &list);
            assert_eq!(rows.len(), 2, "{query}: {rows:?}");
            assert_eq!(
                handle_key(&snap, key(KeyCode::Enter), &mut list, &mut chrome),
                None
            );
            assert_eq!(list.setting_picker.as_ref().map(|p| p.id), Some(id));
        }
    }

    #[test]
    fn refreshing_filtered_settings_does_not_redirect_confirmation() {
        let mut old = sample_snapshot();
        old.permission_bypass = true;
        let new = sample_snapshot();
        let mut list = ModalListState::new();
        let mut chrome = ModalWindowState::new();
        list.query = "always".into();
        assert_eq!(
            handle_key(&old, key(KeyCode::Enter), &mut list, &mut chrome),
            None
        );
        assert!(list.setting_picker.is_some());
        refresh_selection(&old, &new, &mut list);
        assert!(list.setting_picker.is_some());
        assert_eq!(
            handle_key(&new, key(KeyCode::Enter), &mut list, &mut chrome),
            None
        );
        handle_key(&new, key(KeyCode::Esc), &mut list, &mut chrome);
        assert!(list.search_active);
        assert_eq!(
            handle_key(&new, key(KeyCode::Enter), &mut list, &mut chrome),
            None
        );
    }

    #[test]
    fn settings_choose_and_cancel_without_mutating_parent_selection() {
        let snap = sample_snapshot();
        let mut list = ModalListState::new();
        let mut chrome = ModalWindowState::new();
        let mut press = |code| handle_key(&snap, key(code), &mut list, &mut chrome);
        assert_eq!(press(KeyCode::Enter), None);
        assert_eq!(press(KeyCode::Down), None);
        assert_eq!(press(KeyCode::Esc), None);
        assert_eq!(press(KeyCode::Char(' ')), None);
        assert_eq!(press(KeyCode::Down), None);
        assert_eq!(press(KeyCode::Down), None);
        assert_eq!(
            press(KeyCode::Enter),
            Some(InputEvent::SelectSetting(SettingChoice::Permission(
                shell::PermissionMode::Auto
            )))
        );
        assert!(list.setting_picker.is_some());
        handle_key(&snap, key(KeyCode::Left), &mut list, &mut chrome);
        assert!(list.setting_picker.is_none());
        assert_eq!(list.selected, 1);
    }

    #[test]
    fn settings_apply_stays_in_each_picker_and_tracks_the_confirmed_value() {
        for &(label, id) in rows() {
            if matches!(id, SettingId::Timestamps | SettingId::WorktreeCloneDeps) {
                continue;
            }
            let old = sample_snapshot();
            let mut list = ModalListState::new();
            let mut chrome = ModalWindowState::new();
            list.query = label.to_lowercase();
            handle_key(&old, key(KeyCode::Enter), &mut list, &mut chrome);
            let current = SettingChoice::current(id, &old).unwrap();
            let choices = SettingChoice::options(id, &old);
            let direction = if choices[0] == current {
                KeyCode::Down
            } else {
                KeyCode::Home
            };
            handle_key(&old, key(direction), &mut list, &mut chrome);
            let Some(InputEvent::SelectSetting(choice)) =
                handle_key(&old, key(KeyCode::Enter), &mut list, &mut chrome)
            else {
                panic!("expected a new choice for {label}");
            };
            assert!(list.setting_picker.is_some(), "{label}");
            let mut new = old.clone();
            assert_eq!(choice.apply(&mut new), id);
            refresh_selection(&old, &new, &mut list);
            let picker = list.setting_picker.as_ref().unwrap();
            assert_eq!(picker.choices[picker.current.unwrap()], choice, "{label}");
            assert_eq!(
                handle_key(&new, key(KeyCode::Enter), &mut list, &mut chrome),
                None
            );
            assert!(list.setting_picker.is_some(), "{label}");
            handle_key(&new, key(KeyCode::Esc), &mut list, &mut chrome);
            assert!(list.setting_picker.is_none());
            let visible = visible_rows(&settings_groups(&prepare_settings(&new)), &list);
            assert_eq!(
                selected_leaf_id(&visible, &list).as_deref(),
                Some(leaf_id(id))
            );
        }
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
                        lines.extend(setting_details(snapshot, id, width));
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
        assert_eq!(event, None);
        handle_key(&snap, key(KeyCode::Esc), &mut list, &mut chrome);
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

    #[test]
    fn settings_l_types_instead_of_expanding_even_when_list_focused() {
        let snap = sample_snapshot();
        let mut list = ModalListState::new();
        let mut chrome = ModalWindowState::new();
        handle_key(&snap, key(KeyCode::Char('l')), &mut list, &mut chrome);
        assert!(list.search_active);
        assert_eq!(list.query, "l");
        assert!(list.expanded.is_empty());
    }
}
