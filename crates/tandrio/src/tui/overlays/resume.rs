use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chat::TranscriptPreviewLine;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::{
    modal_hit, overlay_blocks_modified_char, paint_modal_header, paint_modal_leaf, OverlayCtx,
    SEARCH_MODAL_SHORTCUTS,
};
use crate::config::ThemePreference;
use crate::tui::card::{paint_overlay_scrollbar, scrollbar_thumb};
use crate::tui::modal_list::{
    backspace_query, dismiss_search, ensure_visible, move_selection, push_query_char,
    push_query_paste, retain_selection, selected_row, set_fold, step_search_or_list,
    sync_selection, toggle_fold, ModalListState, VisibleRow,
};
use crate::tui::modal_window::{
    modal_regions, modal_search_stack, paint_counted_search, paint_search_divider,
    render_centered_status, render_modal_window, render_read_error, resume_expanded_detail_lines,
    ModalListRowStyle, ModalSizing, ModalWindowConfig, ModalWindowState,
};

use crate::ui::{
    InputEvent, ResumeOverlayUpdate, ResumePage, ResumePreviewRequest, ResumeScanStatus,
    ResumeScanUpdate, SessionPickerEntry,
};

const RESUME_MODAL_SHORTCUTS: &[&str] = &[
    "↑/↓ select",
    "Tab page",
    "←/→ expand",
    "PgUp/PgDn details",
    "Enter resume",
    "Del delete",
    "Esc close",
];
const RESUME_DELETE_SHORTCUTS: &[&str] = &["y confirm", "n cancel"];
const RESUME_EMPTY_SHORTCUTS: &[&str] = &["←/→/Tab page", "Esc close"];

#[derive(Clone)]
pub struct ResumeState {
    pub generation: u64,
    pub page: ResumePage,
    pub entries: Arc<Vec<SessionPickerEntry>>,
    index: Arc<ResumeIndex>,
    pub scanning: bool,
    pub unreadable: usize,
    pub directory_error: Option<String>,
    pub pending_delete: bool,
    pub selected_id: Option<String>,
    pub expanded: Option<PathBuf>,
    pub active_preview_request: Option<ResumePreviewRequest>,
    pub next_preview_request_id: u64,
    pub transcript_cache: BTreeMap<PathBuf, Result<Vec<TranscriptPreviewLine>, String>>,
    pub query: String,
}

impl ResumeState {
    pub(crate) fn new(generation: u64, scanning: bool, entries: Vec<SessionPickerEntry>) -> Self {
        let mut state = Self {
            generation,
            page: ResumePage::Sessions,
            index: Arc::new(ResumeIndex::new(&entries)),
            entries: Arc::new(entries),
            scanning,
            unreadable: 0,
            directory_error: None,
            pending_delete: false,
            selected_id: None,
            expanded: None,
            active_preview_request: None,
            next_preview_request_id: 0,
            transcript_cache: BTreeMap::new(),
            query: String::new(),
        };
        state.selected_id = state.page_entries().first().map(|e| entry_session_id(e));
        state
    }

    #[cfg(test)]
    pub fn selected_session_id(&self) -> Option<&str> {
        self.selected_id.as_deref()
    }

    pub fn page_entries(&self) -> Vec<&SessionPickerEntry> {
        self.entries
            .iter()
            .filter(|entry| entry_page(entry) == self.page)
            .collect()
    }

    pub fn status_label(&self) -> Option<&'static str> {
        if self.directory_error.is_some() {
            return Some("Could not read sessions");
        }
        if self.index.count(self.page) == 0 {
            if self.scanning {
                return Some("Scanning sessions…");
            }
            return Some(match self.page {
                ResumePage::Sessions => "No other sessions",
                ResumePage::Headless => "No headless sessions",
            });
        }
        let query = self.query.to_lowercase();
        if !self
            .index
            .rows
            .iter()
            .any(|(page, _, text)| *page == self.page && text.contains(&query))
        {
            return Some("No matching sessions");
        }
        None
    }

    /// Applies one generation-guarded directory scan update to the modal state.
    pub fn apply_scan(&mut self, update: ResumeScanUpdate) -> bool {
        if update.generation != self.generation || !self.scanning {
            return false;
        }
        match update.status {
            ResumeScanStatus::Batch(batch) => {
                let entries = Arc::make_mut(&mut self.entries);
                let mut positions: HashMap<_, _> = entries
                    .iter()
                    .enumerate()
                    .map(|(i, e)| (e.path.clone(), i))
                    .collect();
                for entry in batch {
                    if let Some(&i) = positions.get(&entry.path) {
                        entries[i] = entry;
                    } else {
                        positions.insert(entry.path.clone(), entries.len());
                        entries.push(entry);
                    }
                }
                sort_entries(entries);
                self.index = Arc::new(ResumeIndex::new(entries));
                self.directory_error = None;
                let keep_selected = self.selected_id.as_deref().is_some_and(|id| {
                    self.page_entries()
                        .iter()
                        .any(|e| entry_session_id(e) == id)
                });
                if !keep_selected {
                    self.selected_id = self.page_entries().first().map(|e| entry_session_id(e));
                }
                true
            }
            ResumeScanStatus::Finished { unreadable } => {
                self.scanning = false;
                self.unreadable = unreadable;
                true
            }
            ResumeScanStatus::DirectoryError(error) => {
                self.scanning = false;
                self.entries = Arc::default();
                self.index = Arc::default();
                self.directory_error = Some(error);
                self.pending_delete = false;
                self.selected_id = None;
                self.expanded = None;
                self.active_preview_request = None;
                true
            }
        }
    }

    /// Applies an off-event-loop transcript preview only if it still matches the active expanded request.
    pub fn apply_preview(
        &mut self,
        request: ResumePreviewRequest,
        result: Result<Vec<TranscriptPreviewLine>, String>,
    ) -> bool {
        if request.generation != self.generation
            || self.active_preview_request.as_ref() != Some(&request)
        {
            return false;
        }
        let Some(entry_path) = self
            .page_entries()
            .into_iter()
            .find(|entry| {
                entry_session_id(entry) == request.session_id
                    && self.expanded.as_ref() == Some(&entry.path)
            })
            .map(|entry| entry.path.clone())
        else {
            return false;
        };
        self.active_preview_request = None;
        self.transcript_cache.insert(entry_path, result);
        true
    }
}

pub(crate) fn entry_page(entry: &SessionPickerEntry) -> ResumePage {
    match entry.creation_source {
        Some(protocol::SessionCreationSource::Headless) => ResumePage::Headless,
        Some(protocol::SessionCreationSource::Interactive) | None => ResumePage::Sessions,
    }
}

pub(crate) fn entry_session_id(entry: &SessionPickerEntry) -> String {
    entry.session_id()
}

fn sort_entries(entries: &mut [SessionPickerEntry]) {
    entries.sort_by(|a, b| {
        let key = |entry: &SessionPickerEntry| {
            let millis = entry
                .modified
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let name = entry
                .path
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default();
            (millis, name)
        };
        key(b).cmp(&key(a))
    });
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

/// Shared across frame snapshots. Only a scan or reset can change the entries.
#[derive(Default)]
struct ResumeIndex {
    by_id: HashMap<String, usize>,
    rows: Vec<(ResumePage, String, String)>,
    sessions: usize,
}

impl ResumeIndex {
    fn new(entries: &[SessionPickerEntry]) -> Self {
        let mut index = Self::default();
        for (i, entry) in entries.iter().enumerate() {
            let page = entry_page(entry);
            index.sessions += usize::from(page == ResumePage::Sessions);
            let id = entry.path.to_string_lossy().into_owned();
            let search = format!(
                "{} {} {}",
                entry.title,
                entry.git_branch.as_deref().unwrap_or_default(),
                entry.last_turn_label().unwrap_or_default()
            )
            .to_lowercase();
            index.by_id.insert(id.clone(), i);
            index.rows.push((page, id, search));
        }
        index
    }
    fn count(&self, page: ResumePage) -> usize {
        match page {
            ResumePage::Sessions => self.sessions,
            ResumePage::Headless => self.rows.len() - self.sessions,
        }
    }
    fn matching(&self, page: ResumePage, query: &str) -> Vec<VisibleRow> {
        let needle = query.to_lowercase();
        self.rows
            .iter()
            .filter(|(p, _, search)| *p == page && search.contains(&needle))
            .map(|(_, id, _)| VisibleRow::Leaf {
                group_id: "sessions".into(),
                item_id: id.clone(),
            })
            .collect()
    }
}

fn row_summary(entry: &SessionPickerEntry, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let budget = width.saturating_sub(5) / 2;
    let mut text = entry.detail.clone();
    if let Some(result) = entry.last_turn_label() {
        let candidate = format!("{result} · {text}");
        if candidate.width() <= budget {
            text = candidate;
        }
    }
    if let Some(branch) = entry.git_branch.as_deref().filter(|s| !s.is_empty()) {
        let branch = super::changes::sanitize_single_line_display(branch);
        let room = budget.saturating_sub(text.width() + 5);
        if room >= 3 {
            text = format!(
                "⎇ {} · {text}",
                crate::extensions_ui::truncate_ellipsis(&branch, room)
            );
        }
    }
    text
}

fn resume_entry_for_id<'a>(
    state: &'a ResumeState,
    item_id: &str,
) -> Option<&'a SessionPickerEntry> {
    state
        .index
        .by_id
        .get(item_id)
        .and_then(|i| state.entries.get(*i))
        .filter(|e| entry_page(e) == state.page)
}

fn resume_detail_preview<'a>(
    state: &'a ResumeState,
    path: &Path,
) -> Option<Result<&'a [TranscriptPreviewLine], &'a str>> {
    state.transcript_cache.get(path).map(|cached| match cached {
        Ok(lines) => Ok(lines.as_slice()),
        Err(_) => Err("Could not load transcript preview"),
    })
}

fn resume_expanded_details(
    theme: ThemePreference,
    state: &ResumeState,
    rows: &[VisibleRow],
    list: &ModalListState,
    width: usize,
    context: &ResumeRenderContext<'_>,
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
    let preview = resume_detail_preview(state, &entry.path);
    resume_expanded_detail_lines(
        theme,
        entry,
        preview,
        width,
        context.cwd,
        context.home,
        context.now,
    )
}

struct ResumeVisibleContent {
    details: Vec<Line<'static>>,
    inner_w: usize,
}

fn resume_visible_content(
    theme: ThemePreference,
    state: &ResumeState,
    list: &ModalListState,
    list_area: Rect,
    rows: &[VisibleRow],
    context: &ResumeRenderContext<'_>,
) -> ResumeVisibleContent {
    let view_rows = list_area.height as usize;
    let inner_w = if rows.len() > view_rows || state.expanded.is_some() {
        list_area.width.saturating_sub(1) as usize
    } else {
        list_area.width as usize
    };
    let details = if rows.is_empty() || list.search_active {
        Vec::new()
    } else {
        resume_expanded_details(theme, state, rows, list, inner_w, context)
    };
    ResumeVisibleContent { details, inner_w }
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

fn resume_extra_top(content_height: u16) -> u16 {
    u16::from(content_height >= 4)
}

fn list_area(width: u16, height: u16, state: &ResumeState, search_active: bool) -> Rect {
    let (_, content, _) = modal_regions(
        Rect::new(0, 0, width, height),
        &ModalSizing::full(),
        resume_shortcuts(state, search_active),
    );
    modal_search_stack(content, resume_extra_top(content.height))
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

fn selected_entry<'a>(
    state: &'a ResumeState,
    modal_list: &ModalListState,
) -> Option<&'a SessionPickerEntry> {
    let rows = state.index.matching(state.page, &modal_list.query);
    match selected_row(&rows, modal_list)? {
        VisibleRow::Leaf { item_id, .. } => resume_entry_for_id(state, item_id),
        _ => None,
    }
}

fn selected_path(state: &ResumeState, modal_list: &ModalListState) -> Option<PathBuf> {
    selected_entry(state, modal_list).map(|entry| entry.path.clone())
}

pub(crate) fn sync_selected_id(state: &mut ResumeState, modal_list: &mut ModalListState) {
    let selected = selected_entry(state, modal_list);
    // The offset belongs to the expanded session, even when its row index changes.
    if selected.map(|entry| &entry.path) != state.expanded.as_ref() {
        modal_list.detail_scroll = 0;
    }
    state.selected_id = selected.map(entry_session_id);
}

fn sync_list_selection_to_id(state: &mut ResumeState, modal_list: &mut ModalListState) {
    let rows = state.index.matching(state.page, &modal_list.query);
    if rows.is_empty() {
        modal_list.selected = 0;
        modal_list.scroll = 0;
        return;
    }
    if let Some(target_id) = state.selected_id.as_deref() {
        if let Some(idx) = rows.iter().position(|row| match row {
            VisibleRow::Leaf { item_id, .. } => resume_entry_for_id(state, item_id)
                .is_some_and(|entry| entry_session_id(entry) == target_id),
            _ => false,
        }) {
            modal_list.selected = idx;
            modal_list.fresh = false;
            return;
        }
    }
    sync_selection(modal_list, &rows);
    sync_selected_id(state, modal_list);
}

pub(crate) fn switch_page(
    state: &mut ResumeState,
    next: ResumePage,
    modal_list: &mut ModalListState,
) {
    if state.page == next {
        return;
    }
    state.page = next;
    state.pending_delete = false;
    state.expanded = None;
    state.active_preview_request = None;
    state.query.clear();
    *modal_list = ModalListState::new();
    state.selected_id = state.page_entries().first().map(|e| entry_session_id(e));
}

fn expand_selected(state: &mut ResumeState, modal_list: &ModalListState) -> Option<InputEvent> {
    let entry = selected_entry(state, modal_list)?.clone();
    if state.expanded.as_ref() == Some(&entry.path) {
        return None;
    }
    state.expanded = Some(entry.path.clone());
    if matches!(state.transcript_cache.get(&entry.path), Some(Ok(_))) {
        state.active_preview_request = None;
        return None;
    }
    state.transcript_cache.remove(&entry.path);
    state.next_preview_request_id = state.next_preview_request_id.saturating_add(1);
    let request = ResumePreviewRequest {
        generation: state.generation,
        session_id: entry_session_id(&entry),
        request_id: state.next_preview_request_id,
    };
    state.active_preview_request = Some(request.clone());
    Some(InputEvent::LoadResumePreview(request))
}

fn collapse_selected(state: &mut ResumeState, modal_list: &ModalListState) {
    let Some(path) = selected_path(state, modal_list) else {
        return;
    };
    if state.expanded.as_ref() == Some(&path) {
        state.expanded = None;
        state.active_preview_request = None;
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
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    if state.directory_error.is_some() {
        return None;
    }
    if key.code == KeyCode::BackTab
        || (key.code == KeyCode::Tab
            && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT))
    {
        let next = match state.page {
            ResumePage::Sessions => ResumePage::Headless,
            ResumePage::Headless => ResumePage::Sessions,
        };
        switch_page(state, next, modal_list);
        return None;
    }

    let page_empty = state.directory_error.is_some() || state.index.count(state.page) == 0;
    if page_empty {
        match key.code {
            KeyCode::Left if state.page == ResumePage::Headless => {
                switch_page(state, ResumePage::Sessions, modal_list);
            }
            KeyCode::Right if state.page == ResumePage::Sessions => {
                switch_page(state, ResumePage::Headless, modal_list);
            }
            KeyCode::Esc => {
                if state.pending_delete {
                    disarm_delete(state);
                } else {
                    let _ = dismiss_search(modal_list);
                    state.query = modal_list.query.clone();
                }
            }
            _ => {}
        }
        return None;
    }

    let old = state.index.matching(state.page, &modal_list.query);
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
        KeyCode::Delete if !modal_list.search_active && !pending && key.modifiers.is_empty() => {
            modal_chrome.resume_delete_target = None;
            modal_chrome.resume_delete_presented_at = None;
            if selected_path(state, modal_list).is_some() {
                state.pending_delete = true;
            }
            None
        }
        KeyCode::Char('y' | 'Y') if pending => {
            disarm_delete(state);
            // A scan or a burst of keys must not confirm a different or unseen row.
            modal_chrome
                .resume_delete_target
                .take()
                .filter(|path| {
                    selected_entry(state, modal_list).is_some_and(|entry| entry.path == *path)
                })
                .map(InputEvent::DeleteListedSession)
        }
        KeyCode::Char('n' | 'N') if pending => {
            disarm_delete(state);
            None
        }
        KeyCode::Left => {
            if modal_list.search_active {
                None
            } else if pending {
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
            if modal_list.search_active {
                None
            } else if pending {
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
                let req = expand_selected(state, modal_list);
                resume_sync_scroll(modal_list, old.len(), list_view_rows);
                req
            }
        }
        KeyCode::Char(' ') => {
            if pending {
                disarm_delete(state);
                return None;
            }
            if modal_list.search_active || !modal_list.query.is_empty() {
                push_query_char(modal_list, ' ');
                query_changed = true;
            }
            None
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
    state.query = modal_list.query.clone();
    if query_changed || fold_changed {
        let new = state.index.matching(state.page, &modal_list.query);
        retain_selection(modal_list, &old, &new);
        resume_sync_scroll(modal_list, new.len(), list_view_rows);
    }
    sync_selected_id(state, modal_list);
    event
}

pub(crate) fn move_selection_by(
    state: &mut ResumeState,
    delta: i32,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    if state.directory_error.is_some() || state.index.count(state.page) == 0 {
        return;
    }
    disarm_delete(state);
    let rows = state.index.matching(state.page, &modal_list.query);
    sync_selection(modal_list, &rows);
    let list_view_rows = list_view_rows(ctx.width, ctx.height, state, modal_list.search_active);
    if step_search_or_list(modal_list, &rows, delta) {
        resume_sync_scroll(modal_list, rows.len(), list_view_rows);
    }
    sync_selected_id(state, modal_list);
}

pub(crate) fn push_query_chars(
    state: &mut ResumeState,
    chars: impl IntoIterator<Item = char>,
    ctx: OverlayCtx<'_>,
    modal_list: &mut ModalListState,
) {
    if state.directory_error.is_some() || state.index.count(state.page) == 0 {
        return;
    }
    disarm_delete(state);
    let old = state.index.matching(state.page, &modal_list.query);
    push_query_paste(modal_list, chars);
    state.query = modal_list.query.clone();
    let new = state.index.matching(state.page, &modal_list.query);
    retain_selection(modal_list, &old, &new);
    let list_view_rows = list_view_rows(ctx.width, ctx.height, state, modal_list.search_active);
    resume_sync_scroll(modal_list, new.len(), list_view_rows);
    sync_selected_id(state, modal_list);
}

pub(crate) fn apply_update(
    state: &mut ResumeState,
    modal_list: &mut ModalListState,
    modal_chrome: &mut ModalWindowState,
    update: ResumeOverlayUpdate,
    width: u16,
    height: u16,
) -> bool {
    match update {
        ResumeOverlayUpdate::Scan(scan_update) => {
            if !state.apply_scan(scan_update) {
                return false;
            }
            if state.directory_error.is_some() {
                state.query.clear();
                *modal_list = ModalListState::new();
                *modal_chrome = ModalWindowState::new();
                return true;
            }
            if state.index.count(state.page) == 0 {
                *modal_chrome = ModalWindowState::new();
                modal_list.selected = 0;
                modal_list.scroll = 0;
                return true;
            }
            sync_list_selection_to_id(state, modal_list);
            if state.pending_delete
                && modal_chrome.resume_delete_target != selected_path(state, modal_list)
            {
                disarm_delete(state);
            }
            let list_view_rows = list_view_rows(width, height, state, modal_list.search_active);
            let new_rows = state.index.matching(state.page, &modal_list.query);
            resume_sync_scroll(modal_list, new_rows.len(), list_view_rows);
            true
        }
        ResumeOverlayUpdate::Preview { request, result } => state.apply_preview(request, result),
        ResumeOverlayUpdate::Reset {
            generation,
            scanning,
            entries,
        } => {
            refresh_with(
                state,
                modal_list,
                modal_chrome,
                generation,
                scanning,
                entries,
                width,
                height,
            );
            true
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn refresh_with(
    state: &mut ResumeState,
    modal_list: &mut ModalListState,
    modal_chrome: &mut ModalWindowState,
    generation: u64,
    scanning: bool,
    entries: Vec<SessionPickerEntry>,
    width: u16,
    height: u16,
) {
    let page = state.page;
    let new_gen = generation != state.generation;
    if entries.is_empty() {
        let mut reset = ResumeState::new(generation, scanning, entries);
        reset.page = page;
        *state = reset;
        *modal_list = ModalListState::new();
        *modal_chrome = ModalWindowState::new();
        return;
    }
    let old_rows = state.index.matching(state.page, &modal_list.query);
    state.generation = generation;
    state.scanning = scanning;
    state.directory_error = None;
    state.unreadable = 0;
    if new_gen {
        state.active_preview_request = None;
    }
    state.expanded = state
        .expanded
        .take()
        .filter(|path| entries.iter().any(|entry| &entry.path == path));
    state
        .transcript_cache
        .retain(|path, _| state.expanded.as_ref() == Some(path));
    state.index = Arc::new(ResumeIndex::new(&entries));
    state.entries = Arc::new(entries);
    disarm_delete(state);
    let new_rows = state.index.matching(state.page, &modal_list.query);
    retain_selection(modal_list, &old_rows, &new_rows);
    sync_selected_id(state, modal_list);
    let list_view_rows = list_view_rows(width, height, state, modal_list.search_active);
    resume_sync_scroll(modal_list, new_rows.len(), list_view_rows);
}

pub(crate) fn scroll_details(
    theme: ThemePreference,
    state: &mut ResumeState,
    modal_list: &mut ModalListState,
    delta: i32,
    ctx: OverlayCtx<'_>,
) -> bool {
    if modal_list.search_active
        || state.directory_error.is_some()
        || state.index.count(state.page) == 0
    {
        return false;
    }
    // The shorter confirmation footer temporarily exposes more preview rows.
    // Restore the normal viewport before clamping the saved reading position.
    let was_confirming = state.pending_delete;
    disarm_delete(state);
    let area = list_area(ctx.width, ctx.height, state, modal_list.search_active);
    let rows = state.index.matching(state.page, &modal_list.query);
    let content = resume_visible_content(
        theme,
        state,
        modal_list,
        area,
        &rows,
        &ResumeRenderContext {
            cwd: ctx.cwd,
            home: dirs::home_dir().as_deref(),
            now: SystemTime::now(),
        },
    );
    let total = content.details.len();
    let view = area.height as usize;
    let max = total.saturating_sub(view.saturating_sub(1));
    if max == 0 {
        return false;
    }
    let old = modal_list.detail_scroll.min(max);
    // The selected title occupies one row of every detail page.
    let visible_details = area.height.saturating_sub(1).max(1) as i32;
    let clamped_delta = delta.clamp(-visible_details, visible_details);
    let next = (old as i64 + clamped_delta as i64).clamp(0, max as i64) as usize;
    modal_list.detail_scroll = next;
    // At a preview boundary, cancel the confirmation without changing sessions.
    if next != old || was_confirming {
        return true;
    }
    let can_step_list = if clamped_delta > 0 {
        modal_list.selected.saturating_add(1) < rows.len()
    } else if clamped_delta < 0 {
        modal_list.selected > 0
    } else {
        false
    };
    !can_step_list
}

fn unreadable_summary(unreadable: usize) -> String {
    let noun = if unreadable == 1 {
        "session"
    } else {
        "sessions"
    };
    format!("Skipped {unreadable} unreadable {noun}")
}

fn paint_resume_tabs(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    tab_area: Rect,
    chrome: &mut ModalWindowState,
    state: &ResumeState,
) {
    let colors = theme.colors();
    if tab_area.width == 0 || tab_area.height == 0 {
        chrome.resume_tab_rects = None;
        return;
    }
    let sessions_count = state.index.count(ResumePage::Sessions);
    let headless_count = state.index.count(ResumePage::Headless);
    let sessions_label = if sessions_count > 0 {
        format!(" Sessions ({sessions_count}) ")
    } else {
        " Sessions ".to_string()
    };
    let headless_label = if headless_count > 0 {
        format!(" Headless ({headless_count}) ")
    } else {
        " Headless ".to_string()
    };

    let active_style = Style::default()
        .fg(rgb(colors.fg))
        .bg(rgb(colors.select_bg))
        .add_modifier(Modifier::BOLD);
    let inactive_style = Style::default().fg(rgb(colors.dim));
    let (sessions_style, headless_style) = match state.page {
        ResumePage::Sessions => (active_style, inactive_style),
        ResumePage::Headless => (inactive_style, active_style),
    };

    let s_w = (sessions_label.width() as u16).min(tab_area.width);
    let s_rect = Rect::new(tab_area.x, tab_area.y, s_w, 1);
    let gap = u16::from(tab_area.width > s_w);
    let h_x = tab_area.x.saturating_add(s_w).saturating_add(gap);
    let rem_w = tab_area.right().saturating_sub(h_x);
    let h_w = (headless_label.width() as u16).min(rem_w);
    let h_rect = Rect::new(h_x, tab_area.y, h_w, 1);
    chrome.resume_tab_rects = (h_w > 0).then_some([s_rect, h_rect]);

    let mut spans = vec![Span::styled(sessions_label, sessions_style)];
    if gap > 0 {
        spans.push(Span::raw(" "));
    }
    if h_w > 0 {
        spans.push(Span::styled(headless_label, headless_style));
    }

    let used_w = s_w.saturating_add(gap).saturating_add(h_w);
    let badge = if state.scanning {
        Some((
            "Scanning…".to_string(),
            Style::default().fg(rgb(colors.accent_primary)),
        ))
    } else if state.unreadable > 0 && state.directory_error.is_none() {
        Some((
            unreadable_summary(state.unreadable),
            Style::default().fg(rgb(colors.accent_error)),
        ))
    } else {
        None
    };
    if let Some((badge_text, badge_style)) = badge {
        let badge_w = badge_text.width() as u16;
        let spare = tab_area.width.saturating_sub(used_w);
        if spare >= badge_w.saturating_add(2) {
            let pad = spare.saturating_sub(badge_w) as usize;
            spans.push(Span::raw(" ".repeat(pad)));
            spans.push(Span::styled(badge_text, badge_style));
        }
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), tab_area);
}

fn render_status_modal(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    state: &ResumeState,
    area: Rect,
) {
    let cfg = ModalWindowConfig {
        title: "Resume session",
        shortcuts: if state.directory_error.is_some() {
            &["↑/↓ scroll", "Esc close"]
        } else {
            RESUME_EMPTY_SHORTCUTS
        },
        sizing: ModalSizing::full(),
    };
    let Some(areas) = render_modal_window(theme, frame.buffer_mut(), area, chrome, &cfg) else {
        return;
    };
    let mut body = areas.content;
    if let Some(error) = &state.directory_error {
        render_read_error(theme, frame, chrome, body, "Could not read sessions", error);
        return;
    }
    if body.height >= 2 {
        let tabs = Rect::new(body.x, body.y, body.width, 1);
        paint_resume_tabs(theme, frame, tabs, chrome, state);
        body.y += 1;
        body.height -= 1;
    }
    let heading = state.status_label().unwrap_or("No other sessions");
    let detail = if state.scanning {
        "Reading saved sessions in this folder.".to_owned()
    } else if state.unreadable > 0 {
        unreadable_summary(state.unreadable)
    } else {
        match state.page {
            ResumePage::Sessions => {
                "Previous chats appear here. The current chat is hidden.".to_owned()
            }
            ResumePage::Headless => "Sessions started with tandrio -p appear here.".to_owned(),
        }
    };
    render_centered_status(theme, frame.buffer_mut(), body, &[heading, &detail]);
}

pub(crate) struct ResumeRenderContext<'a> {
    pub cwd: &'a Path,
    pub home: Option<&'a Path>,
    pub now: SystemTime,
}

pub(crate) fn render(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    list: &mut ModalListState,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    state: &ResumeState,
    context: ResumeRenderContext<'_>,
) {
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    if state.directory_error.is_none() {
        chrome.error_scroll = None;
    }
    if state.directory_error.is_some() || state.index.count(state.page) == 0 {
        render_status_modal(theme, frame, chrome, state, area);
        return;
    }
    let rows = state.index.matching(state.page, &list.query);
    sync_selection(list, &rows);
    let (title, all_shortcuts) = if state.pending_delete {
        ("Delete this session?", RESUME_DELETE_SHORTCUTS)
    } else if rows.is_empty() {
        ("Resume session", &["Tab page", "Esc clear"][..])
    } else if list.search_active {
        ("Resume session", SEARCH_MODAL_SHORTCUTS)
    } else {
        ("Resume session", RESUME_MODAL_SHORTCUTS)
    };
    let details_area = list_area(area.width, area.height, state, list.search_active);
    let measured = resume_visible_content(theme, state, list, details_area, &rows, &context);
    let details_scrollable =
        measured.details.len() > details_area.height.saturating_sub(1) as usize;
    let shortcuts = super::list_shortcuts(list, all_shortcuts, details_scrollable);
    let cfg = ModalWindowConfig {
        title,
        shortcuts: &shortcuts,
        sizing: ModalSizing::full().reserve_shortcuts(area, all_shortcuts),
    };
    let Some(areas) = render_modal_window(theme, frame.buffer_mut(), area, chrome, &cfg) else {
        return;
    };
    let content = areas.content;
    if content.width == 0 || content.height == 0 {
        return;
    }
    let extra_top = resume_extra_top(content.height);
    if extra_top > 0 {
        let tab_area = Rect::new(content.x, content.y, content.width, 1);
        paint_resume_tabs(theme, frame, tab_area, chrome, state);
    }
    let Some((search, divider, list_area)) = modal_search_stack(content, extra_top) else {
        return;
    };
    if state.pending_delete {
        if let Some(entry) = selected_entry(state, list) {
            let title = tools::sanitize_display_text(&entry.title);
            let label = if title.trim().is_empty() {
                entry_session_id(entry)
            } else {
                title
            };
            frame.render_widget(
                Paragraph::new(crate::extensions_ui::truncate_ellipsis(
                    &format!("Delete “{label}”?"),
                    search.width as usize,
                ))
                .style(Style::default().add_modifier(Modifier::BOLD)),
                search,
            );
            chrome.resume_delete_target = Some(entry.path.clone());
        }
    } else {
        chrome.search_bar_rect = Some(search);
        paint_counted_search(
            theme,
            frame,
            search,
            list,
            rows.len(),
            state.index.count(state.page),
        );
    }
    paint_search_divider(theme, frame.buffer_mut(), divider);
    let content =
        if details_area.width == list_area.width && details_area.height == list_area.height {
            measured
        } else {
            resume_visible_content(theme, state, list, list_area, &rows, &context)
        };
    let details = content.details;
    let inner_w = content.inner_w;
    sync_selection(list, &rows);
    let view_rows = list_area.height as usize;
    if rows.is_empty() {
        render_centered_status(
            theme,
            frame.buffer_mut(),
            list_area,
            &["No matching sessions"],
        );
        return;
    }
    ensure_visible(list, rows.len(), view_rows);
    resume_scroll_to_reveal_details(list, details.len(), view_rows);
    let detail_scroll = list
        .detail_scroll
        .min(details.len().saturating_sub(view_rows.saturating_sub(1)));
    // Search and delete confirmation change the preview viewport only temporarily.
    if !list.search_active && !state.pending_delete {
        list.detail_scroll = detail_scroll;
    }
    let thumb = scrollbar_thumb(
        list.scroll + detail_scroll,
        rows.len() + details.len(),
        view_rows,
    );
    let mut visual_rows = Vec::new();
    for (idx, row) in rows.iter().enumerate().skip(list.scroll).take(view_rows) {
        let selected = !list.search_active && idx == list.selected;
        let line = match row {
            VisibleRow::Header {
                group_id,
                collapsed,
                ..
            } => paint_modal_header(theme, group_id, *collapsed, selected, inner_w, &list.query),
            VisibleRow::Leaf { item_id, .. } => {
                let entry = resume_entry_for_id(state, item_id);
                let expanded = selected && !details.is_empty();
                let summary = entry.map(|e| row_summary(e, inner_w)).unwrap_or_default();
                paint_modal_leaf(
                    theme,
                    (entry.map(|e| e.title.as_str()).unwrap_or(item_id), &summary),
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
                        detail_scroll.saturating_sub(1)
                    } else {
                        detail_scroll
                    })
                    .cloned()
                    .map(|line| (idx, line, true)),
            );
        }
    }
    for (offset, (idx, line, detail)) in visual_rows
        .into_iter()
        .skip(usize::from(view_rows == 1 && detail_scroll > 0))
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
        paint_overlay_scrollbar(theme, frame, list_area, thumb);
    }
}
