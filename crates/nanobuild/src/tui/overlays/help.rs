use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::{
    modal_hit, overlay_blocks_modified_char, paint_modal_header, paint_modal_leaf, OverlayCtx,
    SEARCH_MODAL_SHORTCUTS,
};
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_list::{
    backspace_query, dismiss_search, ensure_visible, move_selection, push_query_char,
    push_query_paste, retain_selection, selected_row, set_fold, step_search_or_list,
    sync_selection, toggle_fold, visible_rows, ModalGroup, ModalLeaf, ModalListState, VisibleRow,
};
use crate::tui::modal_window::{
    modal_regions, modal_search_stack, paint_search_bar, paint_search_divider, render_modal_window,
    ModalListRightAlign, ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::tui::{help_modal_sections, HelpRow, DIM};
use crate::ui::InputEvent;

const HELP_MODAL_SHORTCUTS: &[&str] = &["↑/↓ nav", "←/→ fold", "Esc close"];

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
            move_selection(modal_list, &old, -(list_view_rows.max(1) as i32));
            ensure_visible(modal_list, old.len(), list_view_rows);
        }
        KeyCode::PageDown => {
            modal_list.search_active = false;
            move_selection(modal_list, &old, list_view_rows.max(1) as i32);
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
            if let Some(VisibleRow::Header { group_id, .. }) = selected_row(&old, modal_list) {
                let id = group_id.clone();
                toggle_fold(modal_list, &id);
                fold_changed = true;
            }
        }
        KeyCode::Char(' ') => {
            if modal_list.search_active {
                push_query_char(modal_list, ' ');
                query_changed = true;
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
    let list_view_rows = list_view_rows(ctx.width, ctx.height, modal_list.search_active);
    if step_search_or_list(modal_list, &rows, delta) {
        ensure_visible(modal_list, rows.len(), list_view_rows);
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
    let list_view_rows = list_view_rows(ctx.width, ctx.height, modal_list.search_active);
    ensure_visible(modal_list, new.len(), list_view_rows);
}

fn list_view_rows(width: u16, height: u16, search_active: bool) -> usize {
    let (_, content, _) = modal_regions(
        Rect::new(0, 0, width, height),
        &ModalSizing::large(),
        if search_active {
            SEARCH_MODAL_SHORTCUTS
        } else {
            HELP_MODAL_SHORTCUTS
        },
    );
    let extra = if content.height >= 5 { 1 } else { 0 };
    modal_search_stack(content, extra)
        .map(|(_, _, list)| list.height as usize)
        .unwrap_or(1)
}

fn help_row_search_text(row: &HelpRow) -> String {
    format!("{} {}", row.label, row.detail)
}

fn prepare_help_rows(session_id: &str) -> (Vec<HelpRow>, Vec<HelpRow>, Vec<String>, Vec<String>) {
    let (_, keyboard, commands) = help_modal_sections(session_id);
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
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    list: &mut ModalListState,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    session_id: &str,
) {
    let cfg = ModalWindowConfig {
        title: "Help",
        shortcuts: if list.search_active {
            SEARCH_MODAL_SHORTCUTS
        } else {
            HELP_MODAL_SHORTCUTS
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
    let (session, keyboard, commands) = help_modal_sections(session_id);
    let kb_search: Vec<String> = keyboard.iter().map(help_row_search_text).collect();
    let cmd_search: Vec<String> = commands.iter().map(help_row_search_text).collect();
    let groups = help_modal_groups(&keyboard, &commands, &kb_search, &cmd_search);
    let rows = visible_rows(&groups, list);
    sync_selection(list, &rows);

    let subtitle = Rect {
        x: content.x,
        y: content.y,
        width: content.width,
        height: content.height.min(1),
    };
    let extra = u16::from(content.height >= 5);
    if extra > 0 {
        frame.render_widget(
            Paragraph::new(Span::styled(session, Style::default().fg(rgb(DIM)))),
            subtitle,
        );
    }
    let Some((search, divider, list_area)) = modal_search_stack(content, extra) else {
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
                let label = if group_id == "keyboard" {
                    "Keyboard"
                } else {
                    "Commands"
                };
                paint_modal_header(&format!("{label} ({count})"), *collapsed, selected, inner_w)
            }
            VisibleRow::Leaf { item_id, group_id } => {
                let src = if group_id == "commands" {
                    commands.as_slice()
                } else {
                    keyboard.as_slice()
                };
                let (label, detail) = src
                    .iter()
                    .find(|item| item.label == *item_id)
                    .map(|item| (item.label.as_str(), item.detail.as_str()))
                    .unwrap_or((item_id.as_str(), ""));
                paint_modal_leaf(
                    label,
                    detail,
                    selected,
                    inner_w,
                    None,
                    ModalListRightAlign::Trailing,
                    None,
                    false,
                )
            }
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
