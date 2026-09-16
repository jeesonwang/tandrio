use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use skills::SkillInfo;

use super::{
    modal_hit, overlay_blocks_modified_char, paint_modal_header, paint_modal_leaf, OverlayCtx,
    SEARCH_MODAL_SHORTCUTS,
};
use crate::extensions_ui::{
    compact_source, diagnostic_kind_label, skill_group_header, skill_modal_badge, SkillModalGroup,
};
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_list::{
    backspace_query, dismiss_search, ensure_visible, move_selection, push_query_char,
    push_query_paste, retain_selection, selected_row, set_fold, step_search_or_list,
    sync_selection, toggle_fold, visible_rows, ModalGroup, ModalLeaf, ModalListState, VisibleRow,
};
use crate::tui::modal_window::{
    modal_regions, modal_search_stack, paint_search_bar, paint_search_divider, render_modal_window,
    ModalListBadge, ModalListRightAlign, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::{ACCENT_ERROR, DIM};
use crate::ui::{InputEvent, SkillsOverlayItem};

const SKILLS_MODAL_SHORTCUTS: &[&str] = &[
    "↑/↓ nav",
    "Enter run",
    "space toggle",
    "r reload",
    "←/→ fold",
    "Esc close",
];

const SKILL_GROUP_ORDER: [SkillModalGroup; 4] = [
    SkillModalGroup::Project,
    SkillModalGroup::User,
    SkillModalGroup::Config,
    SkillModalGroup::Diagnostics,
];

#[derive(Clone)]
pub struct SkillsState {
    pub items: Vec<SkillsOverlayItem>,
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

fn skills_skill_columns(skill: &SkillInfo, cwd: &Path, home: Option<&Path>) -> (String, String) {
    let source = compact_source(Path::new(&skill.source), cwd, home);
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
    if !message.is_empty() && !message.eq_ignore_ascii_case(kind) {
        parts.push(message.to_string());
    }
    (
        parts.join("  "),
        compact_source(&diagnostic.path, cwd, home),
    )
}

fn list_view_rows(width: u16, height: u16, search_active: bool) -> usize {
    let (_, content, _) = modal_regions(
        Rect::new(0, 0, width, height),
        &ModalSizing::large(),
        if search_active {
            SEARCH_MODAL_SHORTCUTS
        } else {
            SKILLS_MODAL_SHORTCUTS
        },
    );
    modal_search_stack(content, 0)
        .map(|(_, _, list)| list.height as usize)
        .unwrap_or(1)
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

fn invoke_selected(state: &SkillsState, modal_list: &ModalListState) -> Option<InputEvent> {
    selected_skill(state, modal_list).map(|name| InputEvent::Line(format!("/skills {name}")))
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
    let prep = prepare_skills_modal(state);
    let groups = skills_modal_groups(&prep);
    let old = visible_rows(&groups, modal_list);
    sync_selection(modal_list, &old);
    let list_view_rows = list_view_rows(ctx.width, ctx.height, modal_list.search_active);
    let mut query_changed = false;
    let mut fold_changed = false;
    let event = match key.code {
        KeyCode::Up => {
            if step_search_or_list(modal_list, &old, -1) {
                ensure_visible(modal_list, old.len(), list_view_rows);
            }
            None
        }
        KeyCode::Down => {
            if step_search_or_list(modal_list, &old, 1) {
                ensure_visible(modal_list, old.len(), list_view_rows);
            }
            None
        }
        KeyCode::PageUp => {
            modal_list.search_active = false;
            move_selection(modal_list, &old, -(list_view_rows.max(1) as i32));
            ensure_visible(modal_list, old.len(), list_view_rows);
            None
        }
        KeyCode::PageDown => {
            modal_list.search_active = false;
            move_selection(modal_list, &old, list_view_rows.max(1) as i32);
            ensure_visible(modal_list, old.len(), list_view_rows);
            None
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
            None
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
            None
        }
        KeyCode::Enter => match selected_row(&old, modal_list) {
            Some(VisibleRow::Header { group_id, .. }) => {
                let id = group_id.clone();
                toggle_fold(modal_list, &id);
                fold_changed = true;
                None
            }
            Some(VisibleRow::Leaf { .. }) => invoke_selected(state, modal_list),
            None => None,
        },
        KeyCode::Char(' ') => {
            if modal_list.search_active {
                push_query_char(modal_list, ' ');
                query_changed = true;
                None
            } else {
                toggle_selected(state, modal_list)
            }
        }
        KeyCode::Char('r' | 'R') if !modal_list.search_active => Some(InputEvent::SkillsReload),
        KeyCode::Backspace => {
            backspace_query(modal_list);
            query_changed = true;
            None
        }
        KeyCode::Esc => {
            if let Some(changed) = dismiss_search(modal_list) {
                query_changed = changed;
                None
            } else {
                return None;
            }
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
        ensure_visible(modal_list, new.len(), list_view_rows);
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
    let list_view_rows = list_view_rows(ctx.width, ctx.height, modal_list.search_active);
    if step_search_or_list(modal_list, &rows, delta) {
        ensure_visible(modal_list, rows.len(), list_view_rows);
    }
}

pub(crate) fn push_query_chars(
    state: &SkillsState,
    chars: impl IntoIterator<Item = char>,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    let prep = prepare_skills_modal(state);
    let groups = skills_modal_groups(&prep);
    let old = visible_rows(&groups, modal_list);
    push_query_paste(modal_list, chars);
    let new = visible_rows(&groups, modal_list);
    retain_selection(modal_list, &old, &new);
    let list_view_rows = list_view_rows(ctx.width, ctx.height, modal_list.search_active);
    ensure_visible(modal_list, new.len(), list_view_rows);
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
    let list_view_rows = list_view_rows(width, height, modal_list.search_active);
    ensure_visible(modal_list, new_rows.len(), list_view_rows);
}

pub(crate) fn render(
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    list: &mut ModalListState,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    overlay: &SkillsState,
    cwd: &Path,
    home: Option<&Path>,
) {
    let cfg = ModalWindowConfig {
        title: "Skills",
        shortcuts: if list.search_active {
            SEARCH_MODAL_SHORTCUTS
        } else {
            SKILLS_MODAL_SHORTCUTS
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
    let Some((search, divider, list_area)) = modal_search_stack(content, 0) else {
        return;
    };
    chrome.search_bar_rect = Some(search);
    paint_search_bar(frame, search, &list.query, list.search_active);
    paint_search_divider(frame.buffer_mut(), divider);
    if overlay.items.is_empty() {
        let lines = [
            "No skills found",
            "Place SKILL.md under .nanobuild/skills, .agents/skills, or ~/.nanobuild/skills",
        ];
        for (offset, text) in lines.iter().enumerate() {
            if offset as u16 >= list_area.height {
                break;
            }
            let row_rect = Rect {
                x: list_area.x,
                y: list_area.y.saturating_add(offset as u16),
                width: list_area.width,
                height: 1,
            };
            frame.render_widget(
                Paragraph::new(Span::styled(*text, Style::default().fg(rgb(DIM)))),
                row_rect,
            );
        }
        return;
    }
    let prep = prepare_skills_modal(overlay);
    let groups = skills_modal_groups(&prep);
    let rows = visible_rows(&groups, list);
    sync_selection(list, &rows);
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
            Paragraph::new(Span::styled("No matches", Style::default().fg(rgb(DIM)))),
            list_area,
        );
        return;
    }
    let start = list.scroll.min(rows.len().saturating_sub(1));
    let end = start.saturating_add(view_rows).min(rows.len());
    for (offset, row) in rows[start..end].iter().enumerate() {
        let selected = !list.search_active && start + offset == list.selected;
        let line = match row {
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
                    &skill_group_header(group, *count),
                    *collapsed,
                    selected,
                    inner_w,
                )
            }
            VisibleRow::Leaf { item_id, .. } => overlay
                .items
                .iter()
                .find(|item| skills_overlay_item_key(item) == *item_id)
                .map(|item| match item {
                    SkillsOverlayItem::Skill { skill, .. } => {
                        let (label, right) = skills_skill_columns(skill, cwd, home);
                        let badge = skill_modal_badge(skill).map(|text| ModalListBadge {
                            text,
                            fg: ACCENT_ERROR,
                        });
                        let dim_label = badge.is_some() && !selected;
                        paint_modal_leaf(
                            &label,
                            &right,
                            selected,
                            inner_w,
                            None,
                            ModalListRightAlign::FollowTitle,
                            badge,
                            dim_label,
                        )
                    }
                    SkillsOverlayItem::Diagnostic(diagnostic) => {
                        let (label, right) = skills_diagnostic_columns(diagnostic, cwd, home);
                        paint_modal_leaf(
                            &label,
                            &right,
                            selected,
                            inner_w,
                            None,
                            ModalListRightAlign::FollowTitle,
                            None,
                            false,
                        )
                    }
                })
                .unwrap_or_else(|| {
                    paint_modal_leaf(
                        item_id,
                        "",
                        selected,
                        inner_w,
                        None,
                        ModalListRightAlign::Trailing,
                        None,
                        false,
                    )
                }),
        };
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
