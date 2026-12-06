use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chat::{transcript_preview_from_tail, TranscriptPreviewLine};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;

use super::{
    modal_hit, overlay_blocks_modified_char, paint_modal_header, paint_modal_leaf, OverlayCtx,
    SEARCH_MODAL_SHORTCUTS,
};
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_list::{
    backspace_query, dismiss_search, ensure_visible, move_selection, push_query_char,
    push_query_paste, retain_selection, selected_row, set_fold, step_search_or_list,
    sync_selection, toggle_fold, visible_rows_ex, ModalGroup, ModalLeaf, ModalListState,
    VisibleRow,
};
use crate::tui::modal_window::{
    modal_regions, modal_search_stack, paint_search_bar, paint_search_divider, render_modal_window,
    resume_expanded_detail_lines, ModalListRowStyle, ModalSizing, ModalWindowConfig,
    ModalWindowState,
};
use crate::tui::{DIM, FG};
use crate::ui::{InputEvent, SessionPickerEntry};

const RESUME_MODAL_SHORTCUTS: &[&str] = &[
    "↑/↓ nav",
    "Enter select",
    "d delete",
    "PgUp/PgDn details",
    "←/→ expand",
    "Esc close",
];
const RESUME_DELETE_SHORTCUTS: &[&str] = &["y confirm", "n cancel"];

#[derive(Clone)]
pub struct ResumeState {
    pub entries: Vec<SessionPickerEntry>,
    pub pending_delete: bool,
    pub expanded: Option<PathBuf>,
    pub transcript_cache: BTreeMap<PathBuf, Result<Vec<TranscriptPreviewLine>, String>>,
}

impl ResumeState {
    pub(crate) fn new(entries: Vec<SessionPickerEntry>) -> Self {
        Self {
            entries,
            pending_delete: false,
            expanded: None,
            transcript_cache: BTreeMap::new(),
        }
    }

    pub(crate) fn load_transcript(&mut self, path: &Path) {
        if self.transcript_cache.contains_key(path) {
            return;
        }
        self.transcript_cache.insert(
            path.to_path_buf(),
            transcript_preview_from_tail(path).map_err(|err| err.to_string()),
        );
    }
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

struct ResumeModalPrep {
    ids: Vec<String>,
    search: Vec<String>,
}

fn prepare_resume_modal(state: &ResumeState) -> ResumeModalPrep {
    ResumeModalPrep {
        ids: state
            .entries
            .iter()
            .map(|entry| entry.path.to_string_lossy().into_owned())
            .collect(),
        search: state
            .entries
            .iter()
            .map(|entry| entry.title.clone())
            .collect(),
    }
}

fn resume_modal_groups(prep: &ResumeModalPrep) -> Vec<ModalGroup<'_>> {
    vec![ModalGroup {
        id: "sessions",
        label: "",
        items: prep
            .ids
            .iter()
            .zip(prep.search.iter())
            .map(|(id, search_text)| ModalLeaf {
                id: id.as_str(),
                search_text: search_text.as_str(),
            })
            .collect(),
    }]
}

fn resume_entry_for_id<'a>(
    state: &'a ResumeState,
    item_id: &str,
) -> Option<&'a SessionPickerEntry> {
    state
        .entries
        .iter()
        .find(|entry| entry.path.to_string_lossy() == item_id)
}

fn resume_detail_preview<'a>(
    state: &'a ResumeState,
    path: &Path,
    fallback: &'a mut Option<Result<Vec<TranscriptPreviewLine>, String>>,
) -> Result<&'a [TranscriptPreviewLine], &'a str> {
    if let Some(cached) = state.transcript_cache.get(path) {
        return match cached {
            Ok(lines) => Ok(lines.as_slice()),
            Err(_) => Err("Could not load transcript preview"),
        };
    }
    *fallback = Some(transcript_preview_from_tail(path).map_err(|err| err.to_string()));
    match fallback.as_ref().expect("just stored") {
        Ok(lines) => Ok(lines.as_slice()),
        Err(_) => Err("Could not load transcript preview"),
    }
}

fn resume_expanded_details(
    state: &ResumeState,
    rows: &[VisibleRow],
    list: &ModalListState,
    width: usize,
    cwd: &Path,
    home: Option<&Path>,
    now: SystemTime,
) -> Vec<Line<'static>> {
    let Some(VisibleRow::Leaf { item_id, .. }) = selected_row(rows, list) else {
        return Vec::new();
    };
    let Some(entry) = resume_entry_for_id(state, item_id) else {
        return Vec::new();
    };
    if state.expanded.as_ref() != Some(&entry.path) {
        return Vec::new();
    }
    let mut fallback = None;
    let preview = resume_detail_preview(state, &entry.path, &mut fallback);
    resume_expanded_detail_lines(entry, preview, width, cwd, home, now)
}

struct ResumeVisibleContent {
    rows: Vec<VisibleRow>,
    details: Vec<Line<'static>>,
    inner_w: usize,
}

fn resume_visible_content(
    state: &ResumeState,
    list: &ModalListState,
    list_area: Rect,
    cwd: &Path,
    home: Option<&Path>,
    now: SystemTime,
) -> ResumeVisibleContent {
    let view_rows = list_area.height as usize;
    let prep = prepare_resume_modal(state);
    let groups = resume_modal_groups(&prep);
    let rows = visible_rows_ex(&groups, list, false);
    let inner_w = if rows.len() > view_rows || state.expanded.is_some() {
        list_area.width.saturating_sub(1) as usize
    } else {
        list_area.width as usize
    };
    let details = if rows.is_empty() || list.search_active {
        Vec::new()
    } else {
        resume_expanded_details(state, &rows, list, inner_w, cwd, home, now)
    };
    ResumeVisibleContent {
        rows,
        details,
        inner_w,
    }
}

fn resume_sync_scroll(list: &mut ModalListState, n_rows: usize, view_rows: usize) {
    ensure_visible(list, n_rows, view_rows);
}

fn resume_scroll_to_reveal_details(
    list: &mut ModalListState,
    detail_rows: usize,
    view_rows: usize,
) {
    if detail_rows == 0 || view_rows <= 1 {
        return;
    }
    let title_offset = list.selected.saturating_sub(list.scroll);
    let space_below = view_rows.saturating_sub(title_offset.saturating_add(1));
    if detail_rows <= space_below {
        return;
    }
    let want = detail_rows.min(view_rows.saturating_sub(1));
    let min_scroll = list
        .selected
        .saturating_add(1)
        .saturating_add(want)
        .saturating_sub(view_rows);
    list.scroll = min_scroll.min(list.selected);
}

fn resume_shortcuts(state: &ResumeState, search_active: bool) -> &'static [&'static str] {
    if state.pending_delete {
        RESUME_DELETE_SHORTCUTS
    } else if search_active {
        SEARCH_MODAL_SHORTCUTS
    } else {
        RESUME_MODAL_SHORTCUTS
    }
}

fn list_area(width: u16, height: u16, state: &ResumeState, search_active: bool) -> Rect {
    let (_, content, _) = modal_regions(
        Rect::new(0, 0, width, height),
        &ModalSizing::full(),
        resume_shortcuts(state, search_active),
    );
    modal_search_stack(content, 0)
        .map(|(_, _, list)| list)
        .unwrap_or(Rect::new(0, 0, 1, 1))
}

pub(crate) fn list_view_rows(
    width: u16,
    height: u16,
    state: &ResumeState,
    search_active: bool,
) -> usize {
    list_area(width, height, state, search_active).height.max(1) as usize
}

fn selected_path(state: &ResumeState, modal_list: &ModalListState) -> Option<PathBuf> {
    let prep = prepare_resume_modal(state);
    let groups = resume_modal_groups(&prep);
    let rows = visible_rows_ex(&groups, modal_list, false);
    match selected_row(&rows, modal_list)? {
        VisibleRow::Leaf { item_id, .. } => state
            .entries
            .iter()
            .find(|entry| entry.path.to_string_lossy() == *item_id)
            .map(|entry| entry.path.clone()),
        _ => None,
    }
}

fn expand_selected(state: &mut ResumeState, modal_list: &ModalListState) {
    let Some(path) = selected_path(state, modal_list) else {
        return;
    };
    if state.expanded.as_ref() == Some(&path) {
        return;
    }
    state.expanded = Some(path.clone());
    state.load_transcript(&path);
}

fn collapse_selected(state: &mut ResumeState, modal_list: &ModalListState) {
    let Some(path) = selected_path(state, modal_list) else {
        return;
    };
    if state.expanded.as_ref() == Some(&path) {
        state.expanded = None;
    }
}

pub(crate) fn disarm_delete(state: &mut ResumeState) {
    state.pending_delete = false;
}

pub(crate) fn handle_key(
    state: &mut ResumeState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
    modal_chrome: &mut ModalWindowState,
) -> Option<InputEvent> {
    let _ = modal_chrome;
    if state.entries.is_empty() || overlay_blocks_modified_char(&key) {
        return None;
    }
    let prep = prepare_resume_modal(state);
    let groups = resume_modal_groups(&prep);
    let old = visible_rows_ex(&groups, modal_list, false);
    sync_selection(modal_list, &old);
    let list_view_rows = list_view_rows(ctx.width, ctx.height, state, modal_list.search_active);
    let mut query_changed = false;
    let mut fold_changed = false;
    let pending = state.pending_delete;
    let event = match key.code {
        KeyCode::Up => {
            disarm_delete(state);
            if step_search_or_list(modal_list, &old, -1) {
                resume_sync_scroll(modal_list, old.len(), list_view_rows);
            }
            None
        }
        KeyCode::Down => {
            disarm_delete(state);
            if step_search_or_list(modal_list, &old, 1) {
                resume_sync_scroll(modal_list, old.len(), list_view_rows);
            }
            None
        }
        KeyCode::Char('k' | 'K') if !modal_list.search_active => {
            disarm_delete(state);
            if step_search_or_list(modal_list, &old, -1) {
                resume_sync_scroll(modal_list, old.len(), list_view_rows);
            }
            None
        }
        KeyCode::Char('j' | 'J') if !modal_list.search_active => {
            disarm_delete(state);
            if step_search_or_list(modal_list, &old, 1) {
                resume_sync_scroll(modal_list, old.len(), list_view_rows);
            }
            None
        }
        KeyCode::PageUp => {
            disarm_delete(state);
            modal_list.search_active = false;
            move_selection(modal_list, &old, -(list_view_rows.max(1) as i32));
            resume_sync_scroll(modal_list, old.len(), list_view_rows);
            None
        }
        KeyCode::PageDown => {
            disarm_delete(state);
            modal_list.search_active = false;
            move_selection(modal_list, &old, list_view_rows.max(1) as i32);
            resume_sync_scroll(modal_list, old.len(), list_view_rows);
            None
        }
        KeyCode::Esc => {
            if pending {
                disarm_delete(state);
                None
            } else {
                query_changed = dismiss_search(modal_list)?;
                None
            }
        }
        KeyCode::Enter if pending => None,
        KeyCode::Enter => match selected_row(&old, modal_list) {
            Some(VisibleRow::Header { group_id, .. }) => {
                let id = group_id.clone();
                toggle_fold(modal_list, &id);
                fold_changed = true;
                None
            }
            Some(VisibleRow::Leaf { .. }) => {
                selected_path(state, modal_list).map(InputEvent::ResumeSession)
            }
            None => None,
        },
        KeyCode::Backspace => {
            if pending {
                disarm_delete(state);
            } else {
                backspace_query(modal_list);
                query_changed = true;
            }
            None
        }
        KeyCode::Char('d' | 'D') if !modal_list.search_active => {
            if selected_path(state, modal_list).is_some() {
                state.pending_delete = true;
            }
            None
        }
        KeyCode::Char('y' | 'Y') if pending => {
            disarm_delete(state);
            selected_path(state, modal_list).map(InputEvent::DeleteListedSession)
        }
        KeyCode::Char('n' | 'N') if pending => {
            disarm_delete(state);
            None
        }
        KeyCode::Left => {
            if pending {
                disarm_delete(state);
                None
            } else if selected_row(&old, modal_list).is_some_and(VisibleRow::is_header) {
                if let Some(id) =
                    selected_row(&old, modal_list).map(|row| row.group_id().to_string())
                {
                    set_fold(modal_list, &id, true);
                    fold_changed = true;
                }
                None
            } else {
                collapse_selected(state, modal_list);
                resume_sync_scroll(modal_list, old.len(), list_view_rows);
                None
            }
        }
        KeyCode::Right => {
            if pending {
                disarm_delete(state);
                None
            } else if selected_row(&old, modal_list).is_some_and(VisibleRow::is_header) {
                if let Some(id) =
                    selected_row(&old, modal_list).map(|row| row.group_id().to_string())
                {
                    set_fold(modal_list, &id, false);
                    fold_changed = true;
                }
                None
            } else {
                expand_selected(state, modal_list);
                resume_sync_scroll(modal_list, old.len(), list_view_rows);
                None
            }
        }
        KeyCode::Char('h' | 'H' | 'l' | 'L') => {
            if pending {
                disarm_delete(state);
                None
            } else if selected_row(&old, modal_list).is_some_and(VisibleRow::is_header) {
                if let Some(id) =
                    selected_row(&old, modal_list).map(|row| row.group_id().to_string())
                {
                    set_fold(
                        modal_list,
                        &id,
                        matches!(key.code, KeyCode::Char('h' | 'H')),
                    );
                    fold_changed = true;
                }
                None
            } else if let KeyCode::Char(ch) = key.code {
                push_query_char(modal_list, ch);
                query_changed = true;
                None
            } else {
                None
            }
        }
        KeyCode::Char(ch) => {
            if pending {
                disarm_delete(state);
                return None;
            }
            push_query_char(modal_list, ch);
            query_changed = true;
            None
        }
        _ => None,
    };
    if query_changed || fold_changed {
        let new = visible_rows_ex(&groups, modal_list, false);
        retain_selection(modal_list, &old, &new);
        resume_sync_scroll(modal_list, new.len(), list_view_rows);
    }
    event
}

pub(crate) fn move_selection_by(
    state: &mut ResumeState,
    delta: i32,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    disarm_delete(state);
    let prep = prepare_resume_modal(state);
    let groups = resume_modal_groups(&prep);
    let rows = visible_rows_ex(&groups, modal_list, false);
    sync_selection(modal_list, &rows);
    let list_view_rows = list_view_rows(ctx.width, ctx.height, state, modal_list.search_active);
    if step_search_or_list(modal_list, &rows, delta) {
        resume_sync_scroll(modal_list, rows.len(), list_view_rows);
    }
}

pub(crate) fn push_query_chars(
    state: &mut ResumeState,
    chars: impl IntoIterator<Item = char>,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    if state.entries.is_empty() {
        return;
    }
    modal_list.detail_scroll = 0;
    disarm_delete(state);
    let prep = prepare_resume_modal(state);
    let groups = resume_modal_groups(&prep);
    let old = visible_rows_ex(&groups, modal_list, false);
    push_query_paste(modal_list, chars);
    let new = visible_rows_ex(&groups, modal_list, false);
    retain_selection(modal_list, &old, &new);
    let list_view_rows = list_view_rows(ctx.width, ctx.height, state, modal_list.search_active);
    resume_sync_scroll(modal_list, new.len(), list_view_rows);
}

pub(crate) fn refresh(
    state: &mut ResumeState,
    modal_list: &mut ModalListState,
    entries: Vec<SessionPickerEntry>,
    width: u16,
    height: u16,
) {
    if entries.is_empty() {
        *state = ResumeState::new(entries);
        *modal_list = ModalListState::new();
        return;
    }
    let old_prep = prepare_resume_modal(state);
    let old_groups = resume_modal_groups(&old_prep);
    let old_rows = visible_rows_ex(&old_groups, modal_list, false);
    state.expanded = state
        .expanded
        .take()
        .filter(|path| entries.iter().any(|entry| &entry.path == path));
    state
        .transcript_cache
        .retain(|path, _| state.expanded.as_ref() == Some(path));
    state.entries = entries;
    disarm_delete(state);
    let new_prep = prepare_resume_modal(state);
    let new_groups = resume_modal_groups(&new_prep);
    let new_rows = visible_rows_ex(&new_groups, modal_list, false);
    retain_selection(modal_list, &old_rows, &new_rows);
    let list_view_rows = list_view_rows(width, height, state, modal_list.search_active);
    resume_sync_scroll(modal_list, new_rows.len(), list_view_rows);
}

fn detail_scroll_max(
    state: &ResumeState,
    list: &ModalListState,
    area: Rect,
    cwd: &Path,
    home: Option<&Path>,
    now: SystemTime,
) -> usize {
    if list.search_active {
        return 0;
    }
    let content = resume_visible_content(state, list, area, cwd, home, now);
    let total = content.details.len();
    let view = area.height as usize;
    total.saturating_sub(view.saturating_sub(1))
}

pub(crate) fn scroll_details(
    state: &ResumeState,
    modal_list: &mut ModalListState,
    delta: i32,
    ctx: OverlayCtx<'_>,
) -> bool {
    if modal_list.search_active {
        return false;
    }
    let area = list_area(ctx.width, ctx.height, state, modal_list.search_active);
    let max = detail_scroll_max(
        state,
        modal_list,
        area,
        ctx.cwd,
        dirs::home_dir().as_deref(),
        SystemTime::now(),
    );
    let old = modal_list.detail_scroll.min(max);
    // The selected title occupies one row of every detail page.
    let visible_details = area.height.saturating_sub(1).max(1) as i32;
    let delta = delta.clamp(-visible_details, visible_details);
    let next = (old as i64 + delta as i64).clamp(0, max as i64) as usize;
    modal_list.detail_scroll = next;
    max > 0
}

pub(crate) struct ResumeRenderContext<'a> {
    pub cwd: &'a Path,
    pub home: Option<&'a Path>,
    pub now: SystemTime,
}

fn render_empty(frame: &mut Frame<'_>, area: Rect, chrome: &mut ModalWindowState) {
    let cfg = ModalWindowConfig {
        title: "Resume session",
        shortcuts: &["Esc Back to chat"],
        sizing: ModalSizing::compact(),
    };
    let Some(areas) = render_modal_window(frame.buffer_mut(), area, chrome, &cfg) else {
        return;
    };
    let message = Paragraph::new(vec![
        Line::styled(
            "No past sessions in this folder yet.",
            Style::default().fg(rgb(FG)).add_modifier(Modifier::BOLD),
        ),
        Line::styled(
            "Send a message to start saving history.",
            Style::default().fg(rgb(DIM)),
        ),
    ])
    .wrap(Wrap { trim: true });
    frame.render_widget(message, areas.content);
}

pub(crate) fn render(
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    list: &mut ModalListState,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    state: &ResumeState,
    context: ResumeRenderContext<'_>,
) {
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    if state.entries.is_empty() {
        render_empty(frame, area, chrome);
        return;
    }
    let ResumeRenderContext { cwd, home, now } = context;
    let prep = prepare_resume_modal(state);
    let groups = resume_modal_groups(&prep);
    let rows = visible_rows_ex(&groups, list, false);
    sync_selection(list, &rows);
    let (title, all_shortcuts) = if state.pending_delete {
        ("Delete this session?", RESUME_DELETE_SHORTCUTS)
    } else if list.search_active {
        ("Resume session", SEARCH_MODAL_SHORTCUTS)
    } else {
        ("Resume session", RESUME_MODAL_SHORTCUTS)
    };
    let details_area = list_area(area.width, area.height, state, list.search_active);
    let details_scrollable = detail_scroll_max(state, list, details_area, cwd, home, now) > 0;
    let shortcuts: Vec<_> = all_shortcuts
        .iter()
        .copied()
        .filter(|label| *label != "PgUp/PgDn details" || details_scrollable)
        .collect();
    let cfg = ModalWindowConfig {
        title,
        shortcuts: &shortcuts,
        sizing: ModalSizing::full().reserve_shortcuts(area, all_shortcuts),
    };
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
    let content = resume_visible_content(state, list, list_area, cwd, home, now);
    let rows = content.rows;
    let details = content.details;
    let inner_w = content.inner_w;
    sync_selection(list, &rows);
    let view_rows = list_area.height as usize;
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "No sessions match your search",
                Style::default().fg(rgb(DIM)),
            ))
            .wrap(Wrap { trim: true }),
            list_area,
        );
        return;
    }
    ensure_visible(list, rows.len(), view_rows);
    resume_scroll_to_reveal_details(list, details.len(), view_rows);
    list.detail_scroll = list
        .detail_scroll
        .min(details.len().saturating_sub(view_rows.saturating_sub(1)));
    let thumb = scrollbar_thumb(
        list.scroll + list.detail_scroll,
        rows.len() + details.len(),
        view_rows,
    );
    let mut visual_rows = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let selected = !list.search_active && idx == list.selected;
        let line = match row {
            VisibleRow::Header {
                group_id,
                collapsed,
                ..
            } => paint_modal_header(group_id, *collapsed, selected, inner_w, &list.query),
            VisibleRow::Leaf { item_id, .. } => {
                let entry = resume_entry_for_id(state, item_id);
                let expanded = selected && !details.is_empty();
                paint_modal_leaf(
                    entry.map(|e| e.title.as_str()).unwrap_or(item_id),
                    entry.map(|e| e.detail.as_str()).unwrap_or(""),
                    selected,
                    inner_w,
                    expanded.then_some(false),
                    ModalListRowStyle::default(),
                    &list.query,
                )
            }
        };
        visual_rows.push((idx, line, false));
        if selected {
            visual_rows.extend(
                details
                    .iter()
                    .skip(if view_rows == 1 {
                        list.detail_scroll.saturating_sub(1)
                    } else {
                        list.detail_scroll
                    })
                    .cloned()
                    .map(|line| (idx, line, true)),
            );
        }
    }
    for (offset, (idx, line, detail)) in visual_rows
        .into_iter()
        .skip(list.scroll + usize::from(view_rows == 1 && list.detail_scroll > 0))
        .take(view_rows)
        .enumerate()
    {
        let rect = Rect::new(list_area.x, list_area.y + offset as u16, list_area.width, 1);
        hits.push(if detail {
            (idx, rect, None)
        } else {
            modal_hit(idx, rect, &rows[idx])
        });
        frame.render_widget(Paragraph::new(line), rect);
    }
    if let Some(thumb) = thumb {
        paint_overlay_scrollbar(frame, list_area, thumb);
    }
}
