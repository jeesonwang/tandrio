use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use skills::SkillInfo;

use super::{
    modal_hit, overlay_blocks_modified_char, paint_modal_header, paint_modal_leaf, OverlayCtx,
    SEARCH_MODAL_SHORTCUTS,
};
use crate::config::ThemePreference;
use crate::extensions_ui::{
    compact_source, diagnostic_kind_label, skill_group_header, skill_modal_badge, SkillModalGroup,
};
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_list::{
    backspace_query, detail_body_skip, detail_hides_title, dismiss_search, ensure_heights_visible,
    height_offset, move_selection, push_query_char, push_query_paste, retain_selection,
    scroll_expanded_detail, selected_row, set_fold, step_search_or_list, sync_selection,
    toggle_fold, visible_rows, ModalGroup, ModalLeaf, ModalListState, VisibleRow,
};
use crate::tui::modal_window::{
    modal_regions, modal_search_stack, paint_list_search, paint_search_divider,
    render_centered_status, render_empty_modal, render_modal_window, ModalListBadge,
    ModalListRightAlign, ModalListRowStyle, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::wrap::wrap_display;

use crate::ui::{InputEvent, SkillsOverlayItem};

const SKILLS_MODAL_SHORTCUTS: &[&str] = &[
    "↑/↓ nav",
    "space toggle",
    "r reload",
    "←/→ expand",
    "Esc close",
];

const SKILLS_READ_ONLY_MODAL_SHORTCUTS: &[&str] = &["↑/↓ nav", "←/→ expand", "Esc close"];

const SKILL_GROUP_ORDER: [SkillModalGroup; 4] = [
    SkillModalGroup::Project,
    SkillModalGroup::User,
    SkillModalGroup::Config,
    SkillModalGroup::Diagnostics,
];

#[derive(Clone)]
pub struct SkillsState {
    pub items: Vec<SkillsOverlayItem>,
    pub read_only: bool,
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

struct SkillsModalPrep {
    groups: Vec<SkillModalGroup>,
    ids: Vec<Vec<String>>,
    search: Vec<Vec<String>>,
}

fn skill_group_id(group: SkillModalGroup) -> &'static str {
    match group {
        SkillModalGroup::Project => "project",
        SkillModalGroup::User => "user",
        SkillModalGroup::Config => "config",
        SkillModalGroup::Diagnostics => "diagnostics",
    }
}

fn skill_group_label(group: SkillModalGroup) -> &'static str {
    match group {
        SkillModalGroup::Project => "Project",
        SkillModalGroup::User => "User",
        SkillModalGroup::Config => "Config",
        SkillModalGroup::Diagnostics => "Diagnostics",
    }
}

fn skills_item_search_text(item: &SkillsOverlayItem) -> String {
    match item {
        SkillsOverlayItem::Skill { skill, .. } => {
            format!("{} {}", skill.name, skill.description)
        }
        SkillsOverlayItem::Diagnostic(diagnostic) => {
            let kind = diagnostic_kind_label(diagnostic.kind);
            let parent = diagnostic
                .path
                .parent()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy())
                .unwrap_or_default();
            format!("{kind} {} {parent}", diagnostic.message)
        }
    }
}

fn skills_overlay_item_key(item: &SkillsOverlayItem) -> String {
    match item {
        SkillsOverlayItem::Skill { skill, .. } => skill.name.clone(),
        SkillsOverlayItem::Diagnostic(diagnostic) => {
            format!("d:{}", diagnostic.path.display())
        }
    }
}

fn overlay_skills_item_key(item: &SkillsOverlayItem) -> String {
    match item {
        SkillsOverlayItem::Skill { skill, .. } => format!("s:{}", skill.name),
        SkillsOverlayItem::Diagnostic(diagnostic) => {
            format!("d:{}", diagnostic.path.display())
        }
    }
}

fn prepare_skills_modal(overlay: &SkillsState) -> SkillsModalPrep {
    let mut buckets: [Vec<&SkillsOverlayItem>; 4] = Default::default();
    for item in &overlay.items {
        let group = match item {
            SkillsOverlayItem::Skill { group, .. } => *group,
            SkillsOverlayItem::Diagnostic(_) => SkillModalGroup::Diagnostics,
        };
        let idx = SKILL_GROUP_ORDER
            .iter()
            .position(|candidate| *candidate == group)
            .unwrap_or(0);
        buckets[idx].push(item);
    }
    let mut groups = Vec::new();
    let mut ids = Vec::new();
    let mut search = Vec::new();
    for (idx, items) in buckets.into_iter().enumerate() {
        if items.is_empty() {
            continue;
        }
        groups.push(SKILL_GROUP_ORDER[idx]);
        ids.push(
            items
                .iter()
                .map(|item| skills_overlay_item_key(item))
                .collect(),
        );
        search.push(
            items
                .iter()
                .map(|item| skills_item_search_text(item))
                .collect(),
        );
    }
    SkillsModalPrep {
        groups,
        ids,
        search,
    }
}

fn skills_modal_groups(prep: &SkillsModalPrep) -> Vec<ModalGroup<'_>> {
    prep.groups
        .iter()
        .zip(prep.ids.iter())
        .zip(prep.search.iter())
        .map(|((group, ids), search)| ModalGroup {
            id: skill_group_id(*group),
            label: skill_group_label(*group),
            items: ids
                .iter()
                .zip(search)
                .map(|(id, search_text)| ModalLeaf {
                    id: id.as_str(),
                    search_text: search_text.as_str(),
                })
                .collect(),
        })
        .collect()
}

fn skills_skill_columns(
    skill: &SkillInfo,
    cwd: &Path,
    home: Option<&Path>,
    expanded: bool,
) -> (String, String) {
    let source = compact_source(Path::new(&skill.source), cwd, home);
    if expanded {
        return (skill.name.clone(), source);
    }
    let desc = skill.description.trim();
    let right = if desc.is_empty() {
        source
    } else if source.is_empty() {
        desc.to_string()
    } else {
        format!("{source}  {desc}")
    };
    (skill.name.clone(), right)
}

fn skills_diagnostic_columns(
    diagnostic: &skills::SkillDiagnostic,
    cwd: &Path,
    home: Option<&Path>,
    expanded: bool,
) -> (String, String) {
    let kind = diagnostic_kind_label(diagnostic.kind);
    let mut parts = Vec::new();
    if let Some(parent) = diagnostic
        .path
        .parent()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
    {
        if !parent.is_empty() {
            parts.push(parent);
        }
    }
    parts.push(kind.to_string());
    let message = diagnostic.message.trim();
    if !expanded && !message.is_empty() && !message.eq_ignore_ascii_case(kind) {
        parts.push(message.to_string());
    }
    (
        parts.join("  "),
        compact_source(&diagnostic.path, cwd, home),
    )
}

fn list_metrics(width: u16, height: u16, search_active: bool, read_only: bool) -> (usize, usize) {
    let (_, content, _) = modal_regions(
        Rect::new(0, 0, width, height),
        &ModalSizing::large(),
        if search_active {
            SEARCH_MODAL_SHORTCUTS
        } else if read_only {
            SKILLS_READ_ONLY_MODAL_SHORTCUTS
        } else {
            SKILLS_MODAL_SHORTCUTS
        },
    );
    modal_search_stack(content, 0)
        .map(|(_, _, list)| (list.width as usize, list.height as usize))
        .unwrap_or((1, 1))
}

pub(crate) fn list_view_rows(
    width: u16,
    height: u16,
    search_active: bool,
    read_only: bool,
) -> usize {
    list_metrics(width, height, search_active, read_only).1
}

fn selected_leaf_id(rows: &[VisibleRow], list: &ModalListState) -> Option<String> {
    match selected_row(rows, list) {
        Some(VisibleRow::Leaf { item_id, .. }) => Some(item_id.clone()),
        _ => None,
    }
}

fn item_detail(item: &SkillsOverlayItem) -> &str {
    match item {
        SkillsOverlayItem::Skill { skill, .. } => skill.description.trim(),
        SkillsOverlayItem::Diagnostic(diagnostic) => {
            let message = diagnostic.message.trim();
            if message.is_empty()
                || message.eq_ignore_ascii_case(diagnostic_kind_label(diagnostic.kind))
            {
                ""
            } else {
                message
            }
        }
    }
}

fn detail_lines(text: &str, inner_w: usize) -> Vec<String> {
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

fn row_detail_lines(
    overlay: &SkillsState,
    list: &ModalListState,
    row: &VisibleRow,
    inner_w: usize,
) -> Vec<String> {
    let VisibleRow::Leaf { item_id, .. } = row else {
        return Vec::new();
    };
    if !list.expanded.contains(item_id) {
        return Vec::new();
    }
    let Some(item) = overlay
        .items
        .iter()
        .find(|item| skills_overlay_item_key(item) == *item_id)
    else {
        return Vec::new();
    };
    let mut lines = detail_lines(item_detail(item), inner_w);
    let path = match item {
        SkillsOverlayItem::Skill { skill, .. } => skill.source.to_string(),
        SkillsOverlayItem::Diagnostic(diagnostic) => diagnostic.path.display().to_string(),
    };
    if !path.is_empty() {
        lines.extend(detail_lines(
            &crate::tui::sanitize_single_line_display(&path),
            inner_w,
        ));
    }
    lines
}

fn row_heights(
    overlay: &SkillsState,
    rows: &[VisibleRow],
    list: &ModalListState,
    inner_w: usize,
) -> Vec<usize> {
    rows.iter()
        .map(|row| 1 + row_detail_lines(overlay, list, row, inner_w).len())
        .collect()
}

fn layout_widths(
    list_w: usize,
    view_rows: usize,
    overlay: &SkillsState,
    rows: &[VisibleRow],
    list: &ModalListState,
) -> (usize, Vec<usize>) {
    if list_w == 0 {
        return (0, row_heights(overlay, rows, list, 0));
    }
    let full = row_heights(overlay, rows, list, list_w);
    let total: usize = full.iter().sum();
    if total > view_rows && list_w > 1 {
        let inner = list_w - 1;
        (inner, row_heights(overlay, rows, list, inner))
    } else {
        (list_w, full)
    }
}

pub(crate) fn scroll_details(
    overlay: &SkillsState,
    modal_list: &mut ModalListState,
    delta: i32,
    ctx: OverlayCtx<'_>,
) -> bool {
    if modal_list.search_active {
        return false;
    }
    let prep = prepare_skills_modal(overlay);
    let groups = skills_modal_groups(&prep);
    let rows = visible_rows(&groups, modal_list);
    let (list_w, view_rows) = list_metrics(ctx.width, ctx.height, false, overlay.read_only);
    let (inner_w, _) = layout_widths(list_w, view_rows, overlay, &rows, modal_list);
    let extra = selected_row(&rows, modal_list)
        .map(|row| row_detail_lines(overlay, modal_list, row, inner_w).len())
        .unwrap_or(0);
    scroll_expanded_detail(&mut modal_list.detail_scroll, extra, view_rows, delta)
}

fn pin_skills(
    overlay: &SkillsState,
    modal_list: &mut ModalListState,
    rows: &[VisibleRow],
    term_w: u16,
    term_h: u16,
) {
    let (list_w, view_rows) =
        list_metrics(term_w, term_h, modal_list.search_active, overlay.read_only);
    let (_, heights) = layout_widths(list_w, view_rows, overlay, rows, modal_list);
    ensure_heights_visible(modal_list, &heights, view_rows);
}

pub(crate) struct SkillPaths<'a> {
    pub cwd: &'a Path,
    pub home: Option<&'a Path>,
    pub user_dir: Option<&'a Path>,
}

fn paint_skill_line(
    theme: ThemePreference,
    overlay: &SkillsState,
    list: &ModalListState,
    row: &VisibleRow,
    selected: bool,
    inner_w: usize,
    paths: &SkillPaths<'_>,
) -> Line<'static> {
    match row {
        VisibleRow::Header {
            group_id,
            count,
            collapsed,
        } => {
            let group = match group_id.as_str() {
                "user" => SkillModalGroup::User,
                "config" => SkillModalGroup::Config,
                "diagnostics" => SkillModalGroup::Diagnostics,
                _ => SkillModalGroup::Project,
            };
            paint_modal_header(
                theme,
                &skill_group_header(group, *count),
                *collapsed,
                selected,
                inner_w,
                &list.query,
            )
        }
        VisibleRow::Leaf { item_id, .. } => overlay
            .items
            .iter()
            .find(|item| skills_overlay_item_key(item) == *item_id)
            .map(|item| match item {
                SkillsOverlayItem::Skill { skill, .. } => {
                    let expanded = list.expanded.contains(item_id);
                    let (label, right) =
                        skills_skill_columns(skill, paths.cwd, paths.home, expanded);
                    let badge = skill_modal_badge(skill).map(|text| ModalListBadge {
                        text,
                        fg: theme.colors().accent_error,
                    });
                    let dim_label = badge.is_some() && !selected;
                    paint_modal_leaf(
                        theme,
                        (&label, &right),
                        selected,
                        inner_w,
                        expanded.then_some(false),
                        ModalListRowStyle {
                            align: ModalListRightAlign::FollowTitle,
                            badge,
                            dim_label,
                        },
                        &list.query,
                    )
                }
                SkillsOverlayItem::Diagnostic(diagnostic) => {
                    let expanded = list.expanded.contains(item_id);
                    let (label, right) =
                        skills_diagnostic_columns(diagnostic, paths.cwd, paths.home, expanded);
                    paint_modal_leaf(
                        theme,
                        (&label, &right),
                        selected,
                        inner_w,
                        expanded.then_some(false),
                        ModalListRowStyle {
                            align: ModalListRightAlign::FollowTitle,
                            ..ModalListRowStyle::default()
                        },
                        &list.query,
                    )
                }
            })
            .unwrap_or_else(|| {
                paint_modal_leaf(
                    theme,
                    (item_id, ""),
                    selected,
                    inner_w,
                    None,
                    ModalListRowStyle::default(),
                    &list.query,
                )
            }),
    }
}

fn paint_detail_line(theme: ThemePreference, text: &str) -> Line<'static> {
    Line::from(Span::styled(
        text.to_string(),
        Style::default().fg(rgb(theme.colors().dim)),
    ))
}

fn selected_skill(state: &SkillsState, modal_list: &ModalListState) -> Option<String> {
    let prep = prepare_skills_modal(state);
    let groups = skills_modal_groups(&prep);
    let rows = visible_rows(&groups, modal_list);
    let VisibleRow::Leaf { item_id, .. } = selected_row(&rows, modal_list)? else {
        return None;
    };
    state.items.iter().find_map(|item| match item {
        SkillsOverlayItem::Skill { skill, .. } if skill.name == *item_id => {
            Some(skill.name.clone())
        }
        _ => None,
    })
}

fn selected_item_key(state: &SkillsState, modal_list: &ModalListState) -> Option<String> {
    let prep = prepare_skills_modal(state);
    let groups = skills_modal_groups(&prep);
    let rows = visible_rows(&groups, modal_list);
    match selected_row(&rows, modal_list)? {
        VisibleRow::Leaf { item_id, .. } => state
            .items
            .iter()
            .find(|item| skills_overlay_item_key(item) == *item_id)
            .map(overlay_skills_item_key),
        _ => None,
    }
}

fn toggle_selected(state: &SkillsState, modal_list: &ModalListState) -> Option<InputEvent> {
    selected_skill(state, modal_list).map(|name| InputEvent::SkillsToggle { name })
}

pub(crate) fn handle_key(
    state: &mut SkillsState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
    modal_chrome: &mut ModalWindowState,
) -> Option<InputEvent> {
    let _ = modal_chrome;
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    if state.items.is_empty() {
        return (!state.read_only && matches!(key.code, KeyCode::Char('r' | 'R')))
            .then_some(InputEvent::SkillsReload);
    }
    modal_list.detail_scroll = 0;
    let prep = prepare_skills_modal(state);
    let groups = skills_modal_groups(&prep);
    let old = visible_rows(&groups, modal_list);
    sync_selection(modal_list, &old);
    let list_view_rows = list_view_rows(
        ctx.width,
        ctx.height,
        modal_list.search_active,
        state.read_only,
    );
    let mut query_changed = false;
    let mut fold_changed = false;
    let event = match key.code {
        KeyCode::Up => {
            if step_search_or_list(modal_list, &old, -1) {
                pin_skills(state, modal_list, &old, ctx.width, ctx.height);
            }
            None
        }
        KeyCode::Down => {
            if step_search_or_list(modal_list, &old, 1) {
                pin_skills(state, modal_list, &old, ctx.width, ctx.height);
            }
            None
        }
        KeyCode::PageUp => {
            modal_list.search_active = false;
            move_selection(modal_list, &old, -(list_view_rows.max(1) as i32));
            pin_skills(state, modal_list, &old, ctx.width, ctx.height);
            None
        }
        KeyCode::PageDown => {
            modal_list.search_active = false;
            move_selection(modal_list, &old, list_view_rows.max(1) as i32);
            pin_skills(state, modal_list, &old, ctx.width, ctx.height);
            None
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
            None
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
            None
        }
        KeyCode::Enter => {
            if let Some(VisibleRow::Header { group_id, .. }) = selected_row(&old, modal_list) {
                let id = group_id.clone();
                toggle_fold(modal_list, &id);
                fold_changed = true;
            }
            None
        }
        KeyCode::Char(' ') => {
            if modal_list.search_active {
                push_query_char(modal_list, ' ');
                query_changed = true;
                None
            } else if state.read_only {
                None
            } else {
                toggle_selected(state, modal_list)
            }
        }
        KeyCode::Char('r' | 'R') if !modal_list.search_active => {
            if state.read_only {
                None
            } else {
                Some(InputEvent::SkillsReload)
            }
        }
        KeyCode::Backspace => {
            backspace_query(modal_list);
            query_changed = true;
            None
        }
        KeyCode::Esc => {
            query_changed = dismiss_search(modal_list)?;
            None
        }
        KeyCode::Char(ch) => {
            push_query_char(modal_list, ch);
            query_changed = true;
            None
        }
        _ => None,
    };
    if query_changed || fold_changed {
        let new = visible_rows(&groups, modal_list);
        retain_selection(modal_list, &old, &new);
        pin_skills(state, modal_list, &new, ctx.width, ctx.height);
    }
    event
}

pub(crate) fn move_selection_by(
    state: &SkillsState,
    delta: i32,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    let prep = prepare_skills_modal(state);
    let groups = skills_modal_groups(&prep);
    let rows = visible_rows(&groups, modal_list);
    sync_selection(modal_list, &rows);
    if step_search_or_list(modal_list, &rows, delta) {
        pin_skills(state, modal_list, &rows, ctx.width, ctx.height);
    }
}

pub(crate) fn push_query_chars(
    state: &SkillsState,
    chars: impl IntoIterator<Item = char>,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    if state.items.is_empty() {
        return;
    }
    let prep = prepare_skills_modal(state);
    let groups = skills_modal_groups(&prep);
    let old = visible_rows(&groups, modal_list);
    push_query_paste(modal_list, chars);
    let new = visible_rows(&groups, modal_list);
    retain_selection(modal_list, &old, &new);
    pin_skills(state, modal_list, &new, ctx.width, ctx.height);
}

pub(crate) fn refresh(
    state: &mut Option<SkillsState>,
    modal_list: &mut ModalListState,
    items: Vec<SkillsOverlayItem>,
    width: u16,
    height: u16,
) {
    let Some(overlay) = state.as_mut() else {
        return;
    };
    if items.is_empty() {
        overlay.items = items;
        *modal_list = ModalListState::new();
        return;
    }
    let old_prep = prepare_skills_modal(overlay);
    let old_groups = skills_modal_groups(&old_prep);
    let old_rows = visible_rows(&old_groups, modal_list);
    let selected_key = selected_item_key(overlay, modal_list);
    overlay.items = items;
    let new_prep = prepare_skills_modal(overlay);
    let new_groups = skills_modal_groups(&new_prep);
    let new_rows = visible_rows(&new_groups, modal_list);
    if let Some(key) = selected_key {
        if let Some(index) = new_rows.iter().position(|row| match row {
            VisibleRow::Leaf { item_id, .. } => {
                overlay
                    .items
                    .iter()
                    .find(|item| skills_overlay_item_key(item) == *item_id)
                    .map(overlay_skills_item_key)
                    .as_deref()
                    == Some(key.as_str())
            }
            _ => false,
        }) {
            modal_list.selected = index;
            modal_list.fresh = false;
        } else {
            retain_selection(modal_list, &old_rows, &new_rows);
        }
    } else {
        retain_selection(modal_list, &old_rows, &new_rows);
    }
    pin_skills(overlay, modal_list, &new_rows, width, height);
}

pub(crate) fn render(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    list: &mut ModalListState,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    overlay: &SkillsState,
    paths: &SkillPaths<'_>,
) {
    if overlay.items.is_empty() {
        let path = paths
            .user_dir
            .map(|dir| crate::tui::shorten_cwd(&dir.join("skills"), paths.home))
            .unwrap_or_else(|| "~/.tandrio/skills".into());
        render_empty_modal(
            theme,
            frame,
            chrome,
            "Skills",
            &[
                "No skills found",
                &format!(
                    "Place SKILL.md under .tandrio/skills, .agents/skills, or {}",
                    crate::tui::sanitize_single_line_display(&path)
                ),
            ],
            if overlay.read_only {
                &["Esc close"]
            } else {
                &["r reload", "Esc close"]
            },
        );
        return;
    }
    let prep = prepare_skills_modal(overlay);
    let groups = skills_modal_groups(&prep);
    let rows = visible_rows(&groups, list);
    sync_selection(list, &rows);
    let cfg = ModalWindowConfig {
        title: "Skills",
        shortcuts: &super::list_shortcuts(
            list,
            if list.search_active || rows.is_empty() {
                super::search_shortcuts(!rows.is_empty())
            } else if overlay.read_only {
                SKILLS_READ_ONLY_MODAL_SHORTCUTS
            } else {
                SKILLS_MODAL_SHORTCUTS
            },
            true,
        ),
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
    let Some((search, divider, list_area)) = modal_search_stack(content, 0) else {
        return;
    };
    chrome.search_bar_rect = Some(search);
    paint_list_search(theme, frame, search, list, &rows, &groups);
    paint_search_divider(theme, frame.buffer_mut(), divider);
    let view_rows = list_area.height as usize;
    let (inner_w, heights) =
        layout_widths(list_area.width as usize, view_rows, overlay, &rows, list);
    ensure_heights_visible(list, &heights, view_rows);
    let extra = selected_row(&rows, list)
        .map(|row| row_detail_lines(overlay, list, row, inner_w).len())
        .unwrap_or(0);
    list.detail_scroll = list
        .detail_scroll
        .min((1 + extra).saturating_sub(view_rows.max(1)));
    let visual_n: usize = heights.iter().sum();
    let thumb = scrollbar_thumb(
        height_offset(&heights, 0, list.scroll) + list.detail_scroll,
        visual_n,
        view_rows,
    );
    if rows.is_empty() {
        render_centered_status(theme, frame.buffer_mut(), list_area, &["No matches"]);
        return;
    }
    let start = list.scroll.min(rows.len().saturating_sub(1));
    let mut visual = 0usize;
    let mut idx = start;
    while idx < rows.len() && visual < view_rows {
        let row = &rows[idx];
        let selected = !list.search_active && idx == list.selected;
        let hide_title = detail_hides_title(selected, view_rows, list.detail_scroll);
        if !hide_title {
            let line = paint_skill_line(theme, overlay, list, row, selected, inner_w, paths);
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
        let skip = detail_body_skip(selected, view_rows, list.detail_scroll);
        for text in row_detail_lines(overlay, list, row, inner_w)
            .into_iter()
            .skip(skip)
        {
            if visual >= view_rows {
                break;
            }
            let detail_rect = Rect {
                x: list_area.x,
                y: list_area.y.saturating_add(visual as u16),
                width: list_area.width,
                height: 1,
            };
            frame.render_widget(Paragraph::new(paint_detail_line(theme, &text)), detail_rect);
            visual = visual.saturating_add(1);
        }
        idx = idx.saturating_add(1);
    }
    if let Some(thumb) = thumb {
        paint_overlay_scrollbar(theme, frame, list_area, thumb);
    }
}
