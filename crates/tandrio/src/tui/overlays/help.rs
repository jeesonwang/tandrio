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
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_list::{
    backspace_query, detail_body_skip, detail_hides_title, dismiss_search, ensure_heights_visible,
    move_selection, push_query_char, push_query_paste, retain_selection, scroll_expanded_detail,
    selected_row, set_fold, step_search_or_list, sync_selection, toggle_fold, visible_rows,
    ModalGroup, ModalLeaf, ModalListState, VisibleRow,
};
use crate::tui::modal_window::{
    modal_regions, modal_search_stack, paint_list_search, paint_search_divider,
    render_modal_window, ModalListRowStyle, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::wrap::wrap_display;
use crate::tui::{help_modal_sections, HelpRow};
use crate::ui::InputEvent;

const HELP_MODAL_SHORTCUTS: &[&str] = &["↑/↓ select", "←/→ expand", "Esc close"];

pub struct HelpState {
    pub session_id: String,
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

pub(crate) fn handle_key(
    state: &mut HelpState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
    modal_chrome: &mut ModalWindowState,
) -> Option<InputEvent> {
    let _ = modal_chrome;
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    modal_list.detail_scroll = 0;
    let (keyboard, commands, kb_search, cmd_search) = prepare_help_rows(&state.session_id);
    let groups = help_modal_groups(&keyboard, &commands, &kb_search, &cmd_search);
    let old = visible_rows(&groups, modal_list);
    sync_selection(modal_list, &old);
    let list_view_rows = list_view_rows(ctx.width, ctx.height, modal_list.search_active);
    let mut query_changed = false;
    let mut fold_changed = false;
    match key.code {
        KeyCode::Up => {
            if step_search_or_list(modal_list, &old, -1) {
                pin_help(
                    modal_list, &old, &keyboard, &commands, ctx.width, ctx.height,
                );
            }
        }
        KeyCode::Down => {
            if step_search_or_list(modal_list, &old, 1) {
                pin_help(
                    modal_list, &old, &keyboard, &commands, ctx.width, ctx.height,
                );
            }
        }
        KeyCode::PageUp => {
            modal_list.search_active = false;
            move_selection(modal_list, &old, -(list_view_rows.max(1) as i32));
            pin_help(
                modal_list, &old, &keyboard, &commands, ctx.width, ctx.height,
            );
        }
        KeyCode::PageDown => {
            modal_list.search_active = false;
            move_selection(modal_list, &old, list_view_rows.max(1) as i32);
            pin_help(
                modal_list, &old, &keyboard, &commands, ctx.width, ctx.height,
            );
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
            if let Some(VisibleRow::Header { group_id, .. }) = selected_row(&old, modal_list) {
                let id = group_id.clone();
                toggle_fold(modal_list, &id);
                fold_changed = true;
            }
        }
        KeyCode::Char(' ') => {
            if modal_list.search_active || !modal_list.query.is_empty() {
                push_query_char(modal_list, ' ');
                query_changed = true;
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
        pin_help(
            modal_list, &new, &keyboard, &commands, ctx.width, ctx.height,
        );
    }
    None
}

pub(crate) fn move_help_selection(
    state: &mut HelpState,
    delta: i32,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    let (keyboard, commands, kb_search, cmd_search) = prepare_help_rows(&state.session_id);
    let groups = help_modal_groups(&keyboard, &commands, &kb_search, &cmd_search);
    let rows = visible_rows(&groups, modal_list);
    sync_selection(modal_list, &rows);
    if step_search_or_list(modal_list, &rows, delta) {
        pin_help(
            modal_list, &rows, &keyboard, &commands, ctx.width, ctx.height,
        );
    }
}

pub(crate) fn push_help_query_chars(
    state: &mut HelpState,
    chars: impl IntoIterator<Item = char>,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    let (keyboard, commands, kb_search, cmd_search) = prepare_help_rows(&state.session_id);
    let groups = help_modal_groups(&keyboard, &commands, &kb_search, &cmd_search);
    let old = visible_rows(&groups, modal_list);
    push_query_paste(modal_list, chars);
    let new = visible_rows(&groups, modal_list);
    retain_selection(modal_list, &old, &new);
    pin_help(
        modal_list, &new, &keyboard, &commands, ctx.width, ctx.height,
    );
}

fn list_metrics(width: u16, height: u16, search_active: bool) -> (usize, usize) {
    let (_, content, _) = modal_regions(
        Rect::new(0, 0, width, height),
        &ModalSizing::large(),
        if search_active {
            SEARCH_MODAL_SHORTCUTS
        } else {
            HELP_MODAL_SHORTCUTS
        },
    );
    modal_search_stack(content, 0)
        .map(|(_, _, list)| (list.width as usize, list.height as usize))
        .unwrap_or((1, 1))
}

pub(crate) fn list_view_rows(width: u16, height: u16, search_active: bool) -> usize {
    list_metrics(width, height, search_active).1
}

fn selected_leaf_id(rows: &[VisibleRow], list: &ModalListState) -> Option<String> {
    match selected_row(rows, list) {
        Some(VisibleRow::Leaf { item_id, .. }) => Some(item_id.clone()),
        _ => None,
    }
}

fn help_detail<'a>(
    keyboard: &'a [HelpRow],
    commands: &'a [HelpRow],
    group_id: &str,
    item_id: &str,
) -> &'a str {
    let src = if group_id == "commands" {
        commands
    } else {
        keyboard
    };
    src.iter()
        .find(|item| item.label == item_id)
        .map(|item| item.detail.as_str())
        .unwrap_or("")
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

fn needs_detail(detail: &str, width: usize) -> bool {
    unicode_width::UnicodeWidthStr::width(detail) > width.saturating_sub(5) / 2
}

fn show_detail(expanded: bool, focused: bool, detail: &str, width: usize) -> bool {
    expanded || focused && needs_detail(detail, width)
}

fn short_hint<'a>(key: &str, full: &'a str, width: usize) -> &'a str {
    if !needs_detail(full, width) {
        return full;
    }
    match key {
        "Enter" => "send / follow up",
        "Shift+Enter" => "new line",
        "Tab" => "complete / focus",
        "Shift+Tab" => "permissions",
        "Esc" => "back / dismiss",
        "Esc Esc" => "rewind / clear",
        "Ctrl+C" => "close / stop",
        "Ctrl+R" => "prompt history",
        "Ctrl+Q" => "queue message",
        "Ctrl+Enter / Ctrl+O" => "steer",
        "Queue" | "empty ↑" => "review queue",
        "PageUp/PageDown" => "scroll",
        "Ctrl+V / Alt+V" => "paste image",
        "Ctrl+D" => "exit",
        "Ctrl+T" => "toggle todos",
        "Ctrl+A" => "line start",
        "Ctrl+E" => "line end",
        "Ctrl+U" => "cut to start",
        "Ctrl+K" => "cut to end",
        "Ctrl+W" => "cut word",
        "Ctrl+Backspace" => "delete back",
        "Ctrl+Delete" => "delete word",
        "Ctrl+Y" => "paste cut",
        _ => full,
    }
}

fn row_detail_lines(
    focused: bool,
    list: &ModalListState,
    row: &VisibleRow,
    keyboard: &[HelpRow],
    commands: &[HelpRow],
    inner_w: usize,
) -> Vec<String> {
    let VisibleRow::Leaf { item_id, group_id } = row else {
        return Vec::new();
    };
    let detail = help_detail(keyboard, commands, group_id, item_id);
    if !show_detail(list.expanded.contains(item_id), focused, detail, inner_w) {
        return Vec::new();
    }
    detail_lines(detail, inner_w)
}

fn row_visual_height(
    focused: bool,
    list: &ModalListState,
    row: &VisibleRow,
    keyboard: &[HelpRow],
    commands: &[HelpRow],
    inner_w: usize,
) -> usize {
    1 + row_detail_lines(focused, list, row, keyboard, commands, inner_w).len()
}

fn visual_offset(
    rows: &[VisibleRow],
    list: &ModalListState,
    keyboard: &[HelpRow],
    commands: &[HelpRow],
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
        .enumerate()
        .map(|(i, row)| {
            row_visual_height(
                !list.search_active && from + i == list.selected,
                list,
                row,
                keyboard,
                commands,
                inner_w,
            )
        })
        .sum()
}

fn visual_len(
    rows: &[VisibleRow],
    list: &ModalListState,
    keyboard: &[HelpRow],
    commands: &[HelpRow],
    inner_w: usize,
) -> usize {
    visual_offset(rows, list, keyboard, commands, inner_w, 0, rows.len())
}

fn content_width(
    list_w: usize,
    rows: &[VisibleRow],
    list: &ModalListState,
    keyboard: &[HelpRow],
    commands: &[HelpRow],
    view_rows: usize,
) -> usize {
    if list_w == 0 {
        return 0;
    }
    if visual_len(rows, list, keyboard, commands, list_w) > view_rows && list_w > 1 {
        list_w - 1
    } else {
        list_w
    }
}

fn ensure_help_visible(
    state: &mut ModalListState,
    rows: &[VisibleRow],
    keyboard: &[HelpRow],
    commands: &[HelpRow],
    inner_w: usize,
    view_rows: usize,
) {
    let heights: Vec<usize> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            row_visual_height(
                !state.search_active && i == state.selected,
                state,
                row,
                keyboard,
                commands,
                inner_w,
            )
        })
        .collect();
    ensure_heights_visible(state, &heights, view_rows);
}

pub(crate) fn scroll_details(
    state: &HelpState,
    modal_list: &mut ModalListState,
    delta: i32,
    ctx: OverlayCtx<'_>,
) -> bool {
    if modal_list.search_active {
        return false;
    }
    let (keyboard, commands, kb_search, cmd_search) = prepare_help_rows(&state.session_id);
    let groups = help_modal_groups(&keyboard, &commands, &kb_search, &cmd_search);
    let rows = visible_rows(&groups, modal_list);
    let (list_w, view_rows) = list_metrics(ctx.width, ctx.height, false);
    let inner_w = content_width(list_w, &rows, modal_list, &keyboard, &commands, view_rows);
    let extra = selected_row(&rows, modal_list)
        .map(|row| row_detail_lines(true, modal_list, row, &keyboard, &commands, inner_w).len())
        .unwrap_or(0);
    scroll_expanded_detail(&mut modal_list.detail_scroll, extra, view_rows, delta)
}

fn pin_help(
    modal_list: &mut ModalListState,
    rows: &[VisibleRow],
    keyboard: &[HelpRow],
    commands: &[HelpRow],
    term_w: u16,
    term_h: u16,
) {
    let (list_w, view_rows) = list_metrics(term_w, term_h, modal_list.search_active);
    let inner_w = content_width(list_w, rows, modal_list, keyboard, commands, view_rows);
    ensure_help_visible(modal_list, rows, keyboard, commands, inner_w, view_rows);
}

fn paint_detail_line(theme: ThemePreference, text: &str) -> Line<'static> {
    Line::from(Span::styled(
        text.to_string(),
        Style::default().fg(rgb(theme.colors().dim)),
    ))
}

fn help_row_search_text(row: &HelpRow) -> String {
    format!("{} {}", row.label, row.detail)
}

fn prepare_help_rows(session_id: &str) -> (Vec<HelpRow>, Vec<HelpRow>, Vec<String>, Vec<String>) {
    let (_, mut keyboard, commands) = help_modal_sections(session_id);
    let common = [
        "Enter",
        "Shift+Enter",
        "Tab",
        "@",
        "Ctrl+R",
        "Esc",
        "Ctrl+C",
        "Shift+Tab",
        "Ctrl+Q",
    ];
    keyboard.sort_by_key(|row| {
        common
            .iter()
            .position(|key| *key == row.label)
            .unwrap_or(common.len())
    });
    let kb_search = keyboard.iter().map(help_row_search_text).collect();
    let cmd_search = commands.iter().map(help_row_search_text).collect();
    (keyboard, commands, kb_search, cmd_search)
}

fn help_modal_groups<'a>(
    keyboard: &'a [HelpRow],
    commands: &'a [HelpRow],
    kb_search: &'a [String],
    cmd_search: &'a [String],
) -> Vec<ModalGroup<'a>> {
    vec![
        ModalGroup {
            id: "keyboard",
            label: "Keyboard",
            items: keyboard
                .iter()
                .zip(kb_search)
                .map(|(row, search)| ModalLeaf {
                    id: row.label.as_str(),
                    search_text: search.as_str(),
                })
                .collect(),
        },
        ModalGroup {
            id: "commands",
            label: "Commands",
            items: commands
                .iter()
                .zip(cmd_search)
                .map(|(row, search)| ModalLeaf {
                    id: row.label.as_str(),
                    search_text: search.as_str(),
                })
                .collect(),
        },
    ]
}

pub(crate) fn render(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    list: &mut ModalListState,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    session_id: &str,
) {
    let (keyboard, commands, kb_search, cmd_search) = prepare_help_rows(session_id);
    let groups = help_modal_groups(&keyboard, &commands, &kb_search, &cmd_search);
    let rows = visible_rows(&groups, list);
    sync_selection(list, &rows);
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    let (shortcuts, sizing) =
        super::grouped_list_footer(area, list, &rows, HELP_MODAL_SHORTCUTS, true);
    let cfg = ModalWindowConfig {
        title: "Help",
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
    let inner_w = content_width(list_w, &rows, list, &keyboard, &commands, view_rows);
    ensure_help_visible(list, &rows, &keyboard, &commands, inner_w, view_rows);
    let extra = selected_row(&rows, list)
        .map(|row| {
            row_detail_lines(
                !list.search_active,
                list,
                row,
                &keyboard,
                &commands,
                inner_w,
            )
            .len()
        })
        .unwrap_or(0);
    list.detail_scroll = list
        .detail_scroll
        .min((1 + extra).saturating_sub(view_rows.max(1)));
    let visual_n = visual_len(&rows, list, &keyboard, &commands, inner_w);
    let thumb = scrollbar_thumb(
        visual_offset(&rows, list, &keyboard, &commands, inner_w, 0, list.scroll)
            + list.detail_scroll,
        visual_n,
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
        let hide_title = detail_hides_title(selected, view_rows, list.detail_scroll);
        if !hide_title {
            let line = match row {
                VisibleRow::Header {
                    group_id,
                    count,
                    collapsed,
                } => {
                    let label = if group_id == "keyboard" {
                        "Keyboard"
                    } else {
                        "Commands"
                    };
                    paint_modal_header(
                        theme,
                        &format!("{label} ({count})"),
                        *collapsed,
                        selected,
                        inner_w,
                        &list.query,
                    )
                }
                VisibleRow::Leaf { item_id, group_id } => {
                    let expanded = list.expanded.contains(item_id);
                    let full = help_detail(&keyboard, &commands, group_id, item_id);
                    let detail = if show_detail(expanded, selected, full, inner_w) {
                        ""
                    } else {
                        short_hint(item_id, full, inner_w)
                    };
                    paint_modal_leaf(
                        theme,
                        (item_id, detail),
                        selected,
                        inner_w,
                        expanded.then_some(false),
                        ModalListRowStyle::default(),
                        &list.query,
                    )
                }
            };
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
        for text in row_detail_lines(selected, list, row, &keyboard, &commands, inner_w)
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctx() -> OverlayCtx<'static> {
        OverlayCtx {
            width: 100,
            height: 40,
            page_step: 10,
            queued: &[],
            cwd: Path::new("."),
            subagents: &[],
        }
    }

    #[test]
    fn help_search_finds_ctrl_backspace_by_key_and_modifier() {
        let (keyboard, commands, kb_search, cmd_search) = prepare_help_rows("sess");
        let groups = help_modal_groups(&keyboard, &commands, &kb_search, &cmd_search);
        for query in ["Ctrl+Backspace", "ctrl+", "Backspace"] {
            let mut list = ModalListState::new();
            push_query_paste(&mut list, query.chars());
            assert!(
                visible_rows(&groups, &list).iter().any(|row| matches!(
                    row,
                    VisibleRow::Leaf { item_id, .. } if item_id == "Ctrl+Backspace"
                )),
                "missing delete-previous-word shortcut for {query}"
            );
        }
    }

    #[test]
    fn help_right_expands_enter_and_left_collapses_it() {
        let mut state = HelpState {
            session_id: "sess".into(),
        };
        let mut list = ModalListState::new();
        let mut chrome = ModalWindowState::new();
        assert!(handle_key(
            &mut state,
            key(KeyCode::Right),
            ctx(),
            &mut list,
            &mut chrome
        )
        .is_none());
        assert!(list.expanded.contains("Enter"), "{:?}", list.expanded);
        handle_key(
            &mut state,
            key(KeyCode::Left),
            ctx(),
            &mut list,
            &mut chrome,
        );
        assert!(!list.expanded.contains("Enter"));
    }

    #[test]
    fn help_header_arrows_still_fold_the_group() {
        let mut state = HelpState {
            session_id: "sess".into(),
        };
        let mut list = ModalListState::new();
        let mut chrome = ModalWindowState::new();
        handle_key(&mut state, key(KeyCode::Up), ctx(), &mut list, &mut chrome);
        handle_key(
            &mut state,
            key(KeyCode::Left),
            ctx(),
            &mut list,
            &mut chrome,
        );
        assert!(list.collapsed.contains("keyboard"));
        handle_key(
            &mut state,
            key(KeyCode::Right),
            ctx(),
            &mut list,
            &mut chrome,
        );
        assert!(!list.collapsed.contains("keyboard"));
    }

    #[test]
    fn help_h_and_l_type_search_instead_of_folding() {
        let mut state = HelpState {
            session_id: "sess".into(),
        };
        let mut list = ModalListState::new();
        let mut chrome = ModalWindowState::new();
        handle_key(
            &mut state,
            key(KeyCode::Char('l')),
            ctx(),
            &mut list,
            &mut chrome,
        );
        assert!(list.search_active);
        assert_eq!(list.query, "l");
        assert!(list.expanded.is_empty());

        handle_key(&mut state, key(KeyCode::Esc), ctx(), &mut list, &mut chrome);
        handle_key(&mut state, key(KeyCode::Up), ctx(), &mut list, &mut chrome);
        handle_key(
            &mut state,
            key(KeyCode::Char('h')),
            ctx(),
            &mut list,
            &mut chrome,
        );
        assert!(list.search_active);
        assert_eq!(list.query, "h");
        assert!(list.collapsed.is_empty());
    }
}
