use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyEvent};
use mcp::McpServerStatus;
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
use crate::extensions_ui::{mcp_group_header, mcp_modal_group, truncate_ellipsis, McpModalGroup};
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_list::{
    backspace_query, dismiss_search, move_selection, push_query_char, push_query_paste,
    retain_selection, selected_row, set_fold, step_search_or_list, sync_selection, toggle_fold,
    visible_rows, ModalGroup, ModalLeaf, ModalListState, VisibleRow,
};
use crate::tui::modal_window::{
    modal_regions, modal_search_stack, paint_list_search, paint_search_divider,
    render_centered_status, render_modal_window, ModalListRowStyle, ModalSizing, ModalWindowConfig,
    ModalWindowState,
};
use crate::ui::{InputEvent, McpsOverlayRow};

const MCPS_MODAL_SHORTCUTS: &[&str] = &[
    "↑/↓ select",
    "Enter tools",
    "PgUp/PgDn details",
    "r reconnect",
    "←/→ expand",
    "Esc close",
];

const MCPS_READ_ONLY_MODAL_SHORTCUTS: &[&str] = &[
    "↑/↓ select",
    "Enter tools",
    "PgUp/PgDn details",
    "←/→ expand",
    "Esc close",
];

const MCP_GROUP_ORDER: [McpModalGroup; 3] = [
    McpModalGroup::Ready,
    McpModalGroup::Attention,
    McpModalGroup::Disabled,
];

#[derive(Clone)]
pub struct McpsState {
    pub servers: Vec<McpsOverlayRow>,
    pub expanded: BTreeSet<String>,
    pub read_only: bool,
    pub(super) setup: super::setup::Setup,
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

struct McpsModalPrep {
    groups: Vec<McpModalGroup>,
    ids: Vec<Vec<String>>,
    search: Vec<Vec<String>>,
}

fn mcp_group_id(group: McpModalGroup) -> &'static str {
    match group {
        McpModalGroup::Ready => "ready",
        McpModalGroup::Attention => "attention",
        McpModalGroup::Disabled => "disabled",
    }
}

fn mcp_group_label(group: McpModalGroup) -> &'static str {
    match group {
        McpModalGroup::Ready => "Ready",
        McpModalGroup::Attention => "Needs attention",
        McpModalGroup::Disabled => "Disabled",
    }
}

fn mcp_item_search_text(row: &McpsOverlayRow, group: McpModalGroup) -> String {
    let error = row.last_error.as_deref().unwrap_or("");
    let tools = row.tools.join(" ");
    format!("{} {error} {tools} {}", row.name, mcp_group_label(group))
}

fn prepare_mcps_modal(overlay: &McpsState) -> McpsModalPrep {
    let mut buckets: [Vec<&McpsOverlayRow>; 3] = Default::default();
    for server in &overlay.servers {
        let group = mcp_modal_group(server.status);
        let idx = MCP_GROUP_ORDER
            .iter()
            .position(|candidate| *candidate == group)
            .unwrap_or(0);
        buckets[idx].push(server);
    }
    let mut groups = Vec::new();
    let mut ids = Vec::new();
    let mut search = Vec::new();
    for (idx, items) in buckets.into_iter().enumerate() {
        if items.is_empty() {
            continue;
        }
        let group = MCP_GROUP_ORDER[idx];
        groups.push(group);
        ids.push(items.iter().map(|row| row.name.clone()).collect());
        search.push(
            items
                .iter()
                .map(|row| mcp_item_search_text(row, group))
                .collect(),
        );
    }
    McpsModalPrep {
        groups,
        ids,
        search,
    }
}

fn mcps_modal_groups(prep: &McpsModalPrep) -> Vec<ModalGroup<'_>> {
    prep.groups
        .iter()
        .zip(prep.ids.iter())
        .zip(prep.search.iter())
        .map(|((group, ids), search)| ModalGroup {
            id: mcp_group_id(*group),
            label: mcp_group_label(*group),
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

fn mcp_group_from_id(group_id: &str) -> McpModalGroup {
    match group_id {
        "attention" => McpModalGroup::Attention,
        "disabled" => McpModalGroup::Disabled,
        _ => McpModalGroup::Ready,
    }
}

fn expanded_lines(server: &McpsOverlayRow, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut append = |text: &str| {
        let text = crate::tui::sanitize_single_line_display(text);
        lines.extend(
            crate::tui::wrap_display(&text, width.saturating_sub(4).max(1))
                .into_iter()
                .map(|line| format!("    {line}")),
        );
    };
    if let Some(error) = server.last_error.as_deref().filter(|e| !e.is_empty()) {
        append(error);
    }
    if server.tools.is_empty() {
        append("no tools");
    } else {
        for tool in &server.tools {
            append(tool);
        }
    }
    lines
}

fn mcp_details(row: &VisibleRow, state: &McpsState, width: usize) -> Vec<String> {
    let VisibleRow::Leaf { item_id, .. } = row else {
        return Vec::new();
    };
    if !state.expanded.contains(item_id) {
        return Vec::new();
    }
    state
        .servers
        .iter()
        .find(|server| server.name == *item_id)
        .map(|s| expanded_lines(s, width))
        .unwrap_or_default()
}

fn ensure_mcps_visible(
    list: &mut ModalListState,
    rows: &[VisibleRow],
    overlay: &McpsState,
    (width, visible): (usize, usize),
) -> Vec<usize> {
    let heights: Vec<_> = rows
        .iter()
        .map(|row| 1 + mcp_details(row, overlay, width).len())
        .collect();
    crate::tui::modal_list::ensure_heights_visible(list, &heights, visible);
    heights
}

fn mcp_status_label(status: McpServerStatus) -> &'static str {
    match status {
        McpServerStatus::Disabled => "disabled",
        McpServerStatus::Connecting => "connecting",
        McpServerStatus::Ready => "ready",
        McpServerStatus::Failed => "failed",
        McpServerStatus::AuthRequired => "auth required",
        McpServerStatus::Stopped => "stopped",
    }
}

fn dim_overlay_line(theme: ThemePreference, text: &str, inner_width: usize) -> Line<'static> {
    Line::from(Span::styled(
        truncate_ellipsis(text, inner_width),
        Style::default().fg(rgb(theme.colors().dim)),
    ))
}

fn mcps_server_columns(row: &McpsOverlayRow) -> (String, String) {
    let mut right = format!(
        "{} · {} tools",
        mcp_status_label(row.status),
        row.tool_count
    );
    if let Some(error) = &row.last_error {
        if !error.is_empty() {
            right = format!("{right}  {error}");
        }
    }
    (row.name.clone(), right)
}

fn list_metrics(width: u16, height: u16, search_active: bool, read_only: bool) -> (usize, usize) {
    let (_, content, _) = modal_regions(
        Rect::new(0, 0, width, height),
        &ModalSizing::large(),
        if search_active {
            SEARCH_MODAL_SHORTCUTS
        } else if read_only {
            MCPS_READ_ONLY_MODAL_SHORTCUTS
        } else {
            MCPS_MODAL_SHORTCUTS
        },
    );
    modal_search_stack(content, 0)
        .map(|(_, _, list)| (list.width.saturating_sub(1) as usize, list.height as usize))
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

fn selected_server(state: &McpsState, modal_list: &ModalListState) -> Option<String> {
    let prep = prepare_mcps_modal(state);
    let groups = mcps_modal_groups(&prep);
    let rows = visible_rows(&groups, modal_list);
    match selected_row(&rows, modal_list)? {
        VisibleRow::Leaf { item_id, .. } => Some(item_id.clone()),
        _ => None,
    }
}

fn toggle_expanded(state: &mut McpsState, modal_list: &ModalListState) {
    let Some(name) = selected_server(state, modal_list) else {
        return;
    };
    if !state.expanded.remove(&name) {
        state.expanded.insert(name);
    }
}

fn reconnect_selected(state: &McpsState, modal_list: &ModalListState) -> Option<InputEvent> {
    selected_server(state, modal_list).map(|server| InputEvent::McpsReconnect { server })
}

pub(crate) fn handle_key(
    state: &mut McpsState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
    modal_chrome: &mut ModalWindowState,
) -> Option<InputEvent> {
    let _ = modal_chrome;
    if state.servers.is_empty() || overlay_blocks_modified_char(&key) {
        return None;
    }
    let prep = prepare_mcps_modal(state);
    let groups = mcps_modal_groups(&prep);
    let old = visible_rows(&groups, modal_list);
    sync_selection(modal_list, &old);
    let metrics = list_metrics(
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
                ensure_mcps_visible(modal_list, &old, state, metrics);
            }
            None
        }
        KeyCode::Down => {
            if step_search_or_list(modal_list, &old, 1) {
                ensure_mcps_visible(modal_list, &old, state, metrics);
            }
            None
        }
        KeyCode::PageUp => {
            modal_list.search_active = false;
            move_selection(modal_list, &old, -(metrics.1.max(1) as i32));
            ensure_mcps_visible(modal_list, &old, state, metrics);
            None
        }
        KeyCode::PageDown => {
            modal_list.search_active = false;
            move_selection(modal_list, &old, metrics.1.max(1) as i32);
            ensure_mcps_visible(modal_list, &old, state, metrics);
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
            } else if let Some(name) = selected_server(state, modal_list) {
                if state.expanded.remove(&name) {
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
            } else if let Some(name) = selected_server(state, modal_list) {
                if state.expanded.insert(name) {
                    fold_changed = true;
                }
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
            Some(VisibleRow::Leaf { .. }) => {
                toggle_expanded(state, modal_list);
                ensure_mcps_visible(modal_list, &old, state, metrics);
                None
            }
            None => None,
        },
        KeyCode::Char(' ') => {
            if modal_list.search_active {
                push_query_char(modal_list, ' ');
                query_changed = true;
            }
            None
        }
        KeyCode::Char('r' | 'R') if !modal_list.search_active => {
            if state.read_only {
                None
            } else {
                reconnect_selected(state, modal_list)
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
        ensure_mcps_visible(modal_list, &new, state, metrics);
    }
    event
}

pub(crate) fn move_selection_by(
    state: &McpsState,
    delta: i32,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    let prep = prepare_mcps_modal(state);
    let groups = mcps_modal_groups(&prep);
    let rows = visible_rows(&groups, modal_list);
    sync_selection(modal_list, &rows);
    let metrics = list_metrics(
        ctx.width,
        ctx.height,
        modal_list.search_active,
        state.read_only,
    );
    if step_search_or_list(modal_list, &rows, delta) {
        ensure_mcps_visible(modal_list, &rows, state, metrics);
    }
}

pub(crate) fn push_query_chars(
    state: &McpsState,
    chars: impl IntoIterator<Item = char>,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    if state.servers.is_empty() {
        return;
    }
    modal_list.detail_scroll = 0;
    let prep = prepare_mcps_modal(state);
    let groups = mcps_modal_groups(&prep);
    let old = visible_rows(&groups, modal_list);
    push_query_paste(modal_list, chars);
    let new = visible_rows(&groups, modal_list);
    retain_selection(modal_list, &old, &new);
    let metrics = list_metrics(
        ctx.width,
        ctx.height,
        modal_list.search_active,
        state.read_only,
    );
    ensure_mcps_visible(modal_list, &new, state, metrics);
}

pub(crate) fn refresh(
    state: &mut Option<McpsState>,
    modal_list: &mut ModalListState,
    servers: Vec<McpsOverlayRow>,
    width: u16,
    height: u16,
) {
    let Some(overlay) = state.as_mut() else {
        return;
    };
    if overlay.servers.is_empty() && !servers.is_empty() {
        overlay.setup = Default::default();
        *modal_list = ModalListState::new();
    }
    if servers.is_empty() {
        overlay.servers = servers;
        overlay.expanded.clear();
        *modal_list = ModalListState::new();
        return;
    }
    overlay
        .expanded
        .retain(|name| servers.iter().any(|row| &row.name == name));
    let old_prep = prepare_mcps_modal(overlay);
    let old_groups = mcps_modal_groups(&old_prep);
    let old_rows = visible_rows(&old_groups, modal_list);
    let selected_name = selected_server(overlay, modal_list);
    overlay.servers = servers;
    let new_prep = prepare_mcps_modal(overlay);
    let new_groups = mcps_modal_groups(&new_prep);
    let new_rows = visible_rows(&new_groups, modal_list);
    if let Some(name) = selected_name {
        if let Some(index) = new_rows
            .iter()
            .position(|row| matches!(row, VisibleRow::Leaf { item_id, .. } if *item_id == name))
        {
            modal_list.selected = index;
            modal_list.fresh = false;
        } else {
            retain_selection(modal_list, &old_rows, &new_rows);
        }
    } else {
        retain_selection(modal_list, &old_rows, &new_rows);
    }
    let metrics = list_metrics(width, height, modal_list.search_active, overlay.read_only);
    ensure_mcps_visible(modal_list, &new_rows, overlay, metrics);
}

fn detail_scroll_max(
    state: &McpsState,
    modal_list: &ModalListState,
    width: u16,
    height: u16,
) -> usize {
    if modal_list.search_active {
        return 0;
    }
    let prep = prepare_mcps_modal(state);
    let groups = mcps_modal_groups(&prep);
    let rows = visible_rows(&groups, modal_list);
    let (inner, view) = list_metrics(width, height, modal_list.search_active, state.read_only);
    let total = selected_row(&rows, modal_list)
        .map(|row| mcp_details(row, state, inner).len())
        .unwrap_or_default();
    total.saturating_sub(view.saturating_sub(1))
}

pub(crate) fn scroll_details(
    state: &McpsState,
    modal_list: &mut ModalListState,
    delta: i32,
    ctx: OverlayCtx<'_>,
) -> bool {
    if modal_list.search_active {
        return false;
    }
    let max = detail_scroll_max(state, modal_list, ctx.width, ctx.height);
    let step = list_view_rows(ctx.width, ctx.height, false, state.read_only)
        .saturating_sub(1)
        .max(1) as i32;
    let delta = delta.clamp(-step, step);
    let old = modal_list.detail_scroll.min(max);
    let next = (old as i64 + delta as i64).clamp(0, max as i64) as usize;
    modal_list.detail_scroll = next;
    max > 0
}

pub(crate) fn render(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    list: &mut ModalListState,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    overlay: &McpsState,
    config_path: Option<&std::path::Path>,
) {
    if overlay.servers.is_empty() {
        let path = config_path
            .map(|path| crate::tui::shorten_cwd(path, dirs::home_dir().as_deref()))
            .unwrap_or_else(|| "~/.tandrio/config.toml".into());
        super::setup::EmptyPanel {
            kind: super::setup::Kind::Mcp,
            path: &path,
            setup: &overlay.setup,
            read_only: overlay.read_only,
        }
        .render(theme, frame, chrome, list, hits);
        return;
    }
    let prep = prepare_mcps_modal(overlay);
    let groups = mcps_modal_groups(&prep);
    let rows = visible_rows(&groups, list);
    sync_selection(list, &rows);
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    let all_shortcuts = if overlay.read_only {
        MCPS_READ_ONLY_MODAL_SHORTCUTS
    } else {
        MCPS_MODAL_SHORTCUTS
    };
    let details_scrollable = detail_scroll_max(overlay, list, area.width, area.height) > 0;
    let (mut shortcuts, sizing) =
        super::grouped_list_footer(area, list, &rows, all_shortcuts, details_scrollable);
    if selected_row(&rows, list).is_some_and(VisibleRow::is_header) {
        shortcuts.retain(|label| !matches!(*label, "Enter tools" | "r reconnect"));
    }
    let cfg = ModalWindowConfig {
        title: "MCP servers",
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
    let inner_w = list_area.width.saturating_sub(1) as usize;
    let heights = ensure_mcps_visible(list, &rows, overlay, (inner_w, view_rows));
    let detail_max = heights
        .get(list.selected)
        .copied()
        .unwrap_or(0)
        .saturating_sub(view_rows.max(1));
    list.detail_scroll = list.detail_scroll.min(detail_max);
    let thumb = scrollbar_thumb(
        heights[..list.scroll.min(heights.len())]
            .iter()
            .sum::<usize>()
            + list.detail_scroll,
        heights.iter().sum(),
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
        let line = match row {
            VisibleRow::Header {
                group_id,
                count,
                collapsed,
            } => paint_modal_header(
                theme,
                &mcp_group_header(mcp_group_from_id(group_id), *count),
                *collapsed,
                selected,
                inner_w,
                &list.query,
            ),
            VisibleRow::Leaf { item_id, .. } => overlay
                .servers
                .iter()
                .find(|server| server.name == *item_id)
                .map(|server| {
                    let (label, right) = mcps_server_columns(server);
                    paint_modal_leaf(
                        theme,
                        (&label, &right),
                        selected,
                        inner_w,
                        Some(!overlay.expanded.contains(item_id)),
                        ModalListRowStyle::default(),
                        &list.query,
                    )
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
        };
        let row_rect = Rect {
            x: list_area.x,
            y: list_area.y.saturating_add(visual as u16),
            width: list_area.width,
            height: 1,
        };
        if !(view_rows == 1 && idx == list.selected && list.detail_scroll > 0) {
            hits.push(modal_hit(idx, row_rect, row));
            frame.render_widget(Paragraph::new(line), row_rect);
            visual = visual.saturating_add(1);
        }
        if let VisibleRow::Leaf { item_id, .. } = row {
            if overlay.expanded.contains(item_id) {
                if let Some(server) = overlay
                    .servers
                    .iter()
                    .find(|server| server.name == *item_id)
                {
                    let extras = expanded_lines(server, inner_w);
                    for text in extras.into_iter().skip(if idx == list.selected {
                        if view_rows == 1 {
                            list.detail_scroll.saturating_sub(1)
                        } else {
                            list.detail_scroll
                        }
                    } else {
                        0
                    }) {
                        if visual >= view_rows {
                            break;
                        }
                        let tool_rect = Rect {
                            x: list_area.x,
                            y: list_area.y.saturating_add(visual as u16),
                            width: list_area.width,
                            height: 1,
                        };
                        frame.render_widget(
                            Paragraph::new(dim_overlay_line(theme, &text, inner_w)),
                            tool_rect,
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
