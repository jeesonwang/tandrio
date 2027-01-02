use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use ratatui::Frame;
use tools::{LogAvailability, TaskLogPage, TaskPhase, TaskRecordSnapshot, TerminationReason};
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, paint_modal_header, paint_modal_leaf, OverlayCtx};
use crate::config::ThemePreference;
use crate::tui::modal_window::{
    render_centered_status, render_empty_modal, render_modal_window, ModalListRowStyle,
    ModalSizing, ModalWindowConfig, ModalWindowState,
};
use crate::ui::InputEvent;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TasksViewMode {
    List,
    LogPage {
        owner_session_id: Option<String>,
        task_id: String,
        // Frames clone the overlay state. Share the immutable log payload.
        page: Option<Arc<TaskLogPage>>,
        error: Option<(u64, String)>,
        scroll: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TasksState {
    pub tasks: Vec<TaskRecordSnapshot>,
    pub selected: usize,
    pub list_scroll: std::cell::Cell<usize>,
    pub mode: TasksViewMode,
    page_history: Vec<u64>,
    log_wrap_width: std::cell::Cell<usize>,
}

impl TasksState {
    pub fn new(mut tasks: Vec<TaskRecordSnapshot>) -> Self {
        sort_grouped_tasks(&mut tasks);
        Self {
            tasks,
            selected: 0,
            list_scroll: std::cell::Cell::new(0),
            mode: TasksViewMode::List,
            page_history: Vec::new(),
            log_wrap_width: std::cell::Cell::new(0),
        }
    }

    pub fn is_list_view(&self) -> bool {
        matches!(self.mode, TasksViewMode::List)
    }

    pub fn selected_task(&self) -> Option<&TaskRecordSnapshot> {
        self.tasks.get(self.selected)
    }

    pub fn refresh_tasks(&mut self, mut new_tasks: Vec<TaskRecordSnapshot>) {
        let selected_key = self
            .selected_task()
            .map(|t| (t.owner_session_id.clone(), t.id.clone()));
        sort_grouped_tasks(&mut new_tasks);
        self.tasks = new_tasks;
        if let Some((owner, id)) = selected_key {
            if let Some(idx) = self
                .tasks
                .iter()
                .position(|t| t.owner_session_id == owner && t.id == id)
            {
                self.selected = idx;
            } else {
                self.selected = self.selected.min(self.tasks.len().saturating_sub(1));
            }
        } else {
            self.selected = self.selected.min(self.tasks.len().saturating_sub(1));
        }
    }

    pub fn receive_log_error(
        &mut self,
        owner: Option<String>,
        id: String,
        offset: u64,
        message: String,
    ) {
        if let TasksViewMode::LogPage {
            owner_session_id,
            task_id,
            error,
            ..
        } = &mut self.mode
        {
            if *owner_session_id == owner && *task_id == id {
                *error = Some((offset, message));
            }
        }
    }

    pub fn receive_log_page(&mut self, owner_session_id: Option<String>, page: TaskLogPage) {
        if let TasksViewMode::LogPage {
            owner_session_id: current_owner,
            task_id,
            page: current_page,
            error,
            scroll,
        } = &mut self.mode
        {
            if page.task_id == *task_id && owner_session_id == *current_owner {
                if let Some(old) = current_page.as_ref() {
                    if page.offset > old.offset {
                        self.page_history.push(old.offset);
                    } else if page.offset < old.offset {
                        while self
                            .page_history
                            .last()
                            .is_some_and(|offset| *offset >= page.offset)
                        {
                            self.page_history.pop();
                        }
                    }
                }
                *error = None;
                *current_page = Some(Arc::new(page));
                *scroll = 0;
            }
        }
    }

    pub(crate) fn render_scroll_state(&self) -> (usize, usize) {
        (self.log_wrap_width.get(), self.list_scroll.get())
    }

    pub(crate) fn sync_render_scroll_state(&self, log_wrap_width: usize, list_scroll: usize) {
        self.log_wrap_width.set(log_wrap_width);
        self.list_scroll.set(list_scroll);
    }
}

fn find_task<'a>(
    tasks: &'a [TaskRecordSnapshot],
    owner_session_id: Option<&str>,
    task_id: &str,
) -> Option<&'a TaskRecordSnapshot> {
    tasks
        .iter()
        .find(|t| t.id == task_id && t.owner_session_id.as_deref() == owner_session_id)
}

pub(crate) fn sort_grouped_tasks(tasks: &mut [TaskRecordSnapshot]) {
    tasks.sort_by(|a, b| {
        let phase_order = |p: TaskPhase| match p {
            TaskPhase::Starting | TaskPhase::Running => 0,
            TaskPhase::Draining => 1,
            TaskPhase::Terminal => 2,
        };
        phase_order(a.phase)
            .cmp(&phase_order(b.phase))
            .then_with(|| a.started_at_ms.cmp(&b.started_at_ms))
            .then_with(|| a.owner_agent_path.cmp(&b.owner_agent_path))
            .then_with(|| a.owner_session_id.cmp(&b.owner_session_id))
            .then_with(|| a.id.cmp(&b.id))
    });
}

pub(crate) fn handle_key(
    state: &mut TasksState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match &mut state.mode {
        TasksViewMode::List => handle_list_key(state, key, ctx),
        TasksViewMode::LogPage {
            owner_session_id,
            task_id,
            page,
            error,
            scroll,
        } => {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('q' | 'Q') | KeyCode::Backspace
            ) {
                state.mode = TasksViewMode::List;
                None
            } else if let Some((offset, _)) = error {
                if matches!(key.code, KeyCode::Char('r' | 'R')) {
                    let offset = *offset;
                    *error = None;
                    Some(InputEvent::TasksSelectPage {
                        owner_session_id: owner_session_id.clone(),
                        task_id: task_id.clone(),
                        offset,
                    })
                } else {
                    None
                }
            } else {
                handle_log_page_key(
                    state.tasks.as_slice(),
                    owner_session_id.as_deref(),
                    task_id,
                    page.as_deref(),
                    scroll,
                    key,
                    ctx,
                    &state.page_history,
                    state.log_wrap_width.get(),
                )
            }
        }
    }
}

pub(crate) fn move_selection(state: &mut TasksState, delta: i32, ctx: OverlayCtx<'_>) {
    match &mut state.mode {
        TasksViewMode::List => {
            if state.tasks.is_empty() {
                state.selected = 0;
                return;
            }
            let max_idx = state.tasks.len().saturating_sub(1);
            state.selected = state
                .selected
                .saturating_add_signed(delta as isize)
                .min(max_idx);
        }
        TasksViewMode::LogPage { page, scroll, .. } => {
            let wrap_width = state.log_wrap_width.get();
            let max_scroll = page
                .as_ref()
                .map(|p| {
                    crate::tui::wrap::wrap_display(
                        &p.content,
                        if wrap_width == 0 {
                            ctx.width.max(1) as usize
                        } else {
                            wrap_width
                        },
                    )
                    .len()
                })
                .unwrap_or(0)
                .saturating_sub(1);
            *scroll = scroll.saturating_add_signed(delta as isize).min(max_scroll);
        }
    }
}

fn handle_list_key(
    state: &mut TasksState,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
) -> Option<InputEvent> {
    match key.code {
        KeyCode::Up | KeyCode::Char('k' | 'K') => {
            state.selected = state.selected.saturating_sub(1);
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') => {
            if !state.tasks.is_empty() {
                state.selected = (state.selected + 1).min(state.tasks.len().saturating_sub(1));
            }
            None
        }
        KeyCode::PageUp => {
            state.selected = state.selected.saturating_sub(ctx.page_step.max(1) as usize);
            None
        }
        KeyCode::PageDown => {
            if !state.tasks.is_empty() {
                state.selected = (state.selected + ctx.page_step.max(1) as usize)
                    .min(state.tasks.len().saturating_sub(1));
            }
            None
        }
        KeyCode::Home => {
            state.selected = 0;
            None
        }
        KeyCode::End => {
            if !state.tasks.is_empty() {
                state.selected = state.tasks.len().saturating_sub(1);
            }
            None
        }
        KeyCode::Enter => {
            if let Some(task) = state.selected_task() {
                let owner_session_id = task.owner_session_id.clone();
                let task_id = task.id.clone();
                state.page_history.clear();
                state.mode = TasksViewMode::LogPage {
                    owner_session_id: owner_session_id.clone(),
                    task_id: task_id.clone(),
                    page: None,
                    error: None,
                    scroll: 0,
                };
                Some(InputEvent::TasksSelectPage {
                    owner_session_id,
                    task_id,
                    offset: 0,
                })
            } else {
                None
            }
        }
        KeyCode::Char('x' | 'X' | 's' | 'S') | KeyCode::Delete => {
            if let Some(task) = state.selected_task() {
                if matches!(
                    task.phase,
                    TaskPhase::Starting | TaskPhase::Running | TaskPhase::Draining
                ) {
                    Some(InputEvent::TasksKill {
                        owner_session_id: task.owner_session_id.clone(),
                        task_id: task.id.clone(),
                    })
                } else {
                    None
                }
            } else {
                None
            }
        }
        KeyCode::Esc => None,
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_log_page_key(
    tasks: &[TaskRecordSnapshot],
    owner_session_id: Option<&str>,
    task_id: &str,
    page: Option<&TaskLogPage>,
    scroll: &mut usize,
    key: KeyEvent,
    ctx: OverlayCtx<'_>,
    page_history: &[u64],
    wrap_width: usize,
) -> Option<InputEvent> {
    let max_scroll = page
        .map(|p| {
            crate::tui::wrap::wrap_display(
                &p.content,
                if wrap_width == 0 {
                    ctx.width.max(1) as usize
                } else {
                    wrap_width
                },
            )
            .len()
        })
        .unwrap_or(0)
        .saturating_sub(1);
    match key.code {
        KeyCode::Up | KeyCode::Char('k' | 'K') => {
            *scroll = scroll.saturating_sub(1);
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') => {
            *scroll = scroll.saturating_add(1).min(max_scroll);
            None
        }
        KeyCode::PageUp => {
            *scroll = scroll.saturating_sub(ctx.page_step.max(1) as usize);
            None
        }
        KeyCode::PageDown => {
            *scroll = scroll
                .saturating_add(ctx.page_step.max(1) as usize)
                .min(max_scroll);
            None
        }
        KeyCode::Home => {
            *scroll = 0;
            None
        }
        KeyCode::End => {
            *scroll = max_scroll;
            None
        }
        KeyCode::Char('n' | 'N') | KeyCode::Right => {
            if let Some(p) = page {
                if !p.eof {
                    return Some(InputEvent::TasksSelectPage {
                        owner_session_id: owner_session_id.map(str::to_string),
                        task_id: p.task_id.clone(),
                        offset: p.next_offset,
                    });
                }
            }
            None
        }
        KeyCode::Char('p' | 'P') | KeyCode::Left => {
            if let Some(p) = page {
                if p.offset > 0 {
                    let prev_offset = page_history.last().copied().unwrap_or(0);
                    return Some(InputEvent::TasksSelectPage {
                        owner_session_id: owner_session_id.map(str::to_string),
                        task_id: p.task_id.clone(),
                        offset: prev_offset,
                    });
                }
            }
            None
        }
        KeyCode::Char('x' | 'X' | 's' | 'S') | KeyCode::Delete => {
            let active = find_task(tasks, owner_session_id, task_id)
                .map(|t| {
                    matches!(
                        t.phase,
                        TaskPhase::Starting | TaskPhase::Running | TaskPhase::Draining
                    )
                })
                .unwrap_or_else(|| page.map(|p| !p.completed).unwrap_or(true));
            if active {
                Some(InputEvent::TasksKill {
                    owner_session_id: owner_session_id.map(str::to_string),
                    task_id: task_id.to_string(),
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(crate) fn format_duration(started_at_ms: u64, finished_at_ms: Option<u64>) -> String {
    let elapsed_ms = match finished_at_ms {
        Some(fin) => fin.saturating_sub(started_at_ms),
        None => {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(started_at_ms);
            now_ms.saturating_sub(started_at_ms)
        }
    };
    crate::tui::format_worked(std::time::Duration::from_millis(elapsed_ms))
}

pub(crate) fn format_status(
    phase: TaskPhase,
    termination: Option<&TerminationReason>,
    cleanup_unconfirmed: bool,
) -> String {
    let base = match phase {
        TaskPhase::Starting => "starting".to_string(),
        TaskPhase::Running => "running".to_string(),
        TaskPhase::Draining => "draining".to_string(),
        TaskPhase::Terminal => match termination {
            Some(TerminationReason::Exited(0)) => "completed (exit 0)".to_string(),
            Some(TerminationReason::Exited(code)) => format!("failed (exit {code})"),
            Some(TerminationReason::Signaled(sig)) => format!("failed (signal {sig})"),
            Some(TerminationReason::TimedOut) => "timed out".to_string(),
            Some(TerminationReason::UserStopped) => "stopped by user".to_string(),
            Some(TerminationReason::ModelStopped) => "stopped by model".to_string(),
            Some(TerminationReason::SessionClosed) => "session closed".to_string(),
            Some(TerminationReason::InterruptedOnRestart) => "interrupted on restart".to_string(),
            Some(TerminationReason::WaitError(err)) => format!("wait error: {err}"),
            Some(TerminationReason::Unknown) | None => "unknown".to_string(),
        },
    };
    if cleanup_unconfirmed {
        format!("{base} [unconfirmed cleanup]")
    } else {
        base
    }
}

pub(crate) fn format_log_availability(avail: &LogAvailability) -> &'static str {
    match avail {
        LogAvailability::Available => "available",
        LogAvailability::Unavailable => "unavailable",
        LogAvailability::Incomplete(_) => "incomplete",
        LogAvailability::Evicted => "evicted",
    }
}

pub(crate) fn paint_task_row(
    theme: ThemePreference,
    task: &TaskRecordSnapshot,
    selected: bool,
    width: usize,
) -> Line<'static> {
    let desc = task
        .description
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&task.command);
    let owner = task
        .owner_agent_path
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("/root");
    let id = crate::tui::tool_display::task_label(&task.id);
    let duration = format_duration(task.started_at_ms, task.finished_at_ms);
    let status = format_status(
        task.phase,
        task.termination.as_ref(),
        task.cleanup_unconfirmed,
    );
    let log_avail = format_log_availability(&task.log_availability);
    // The leaf reserves a two-column cursor, a gap and one trailing cell.
    // Never let a longer log label push a visible task name or ID out of view.
    let available = width.saturating_sub(5);
    let full = format!("{duration}  {status}  log: {log_avail}");
    let label = format!("{desc}  {id}  [{owner}]");
    let right = if full.width() <= available / 2 && full.width() + label.width() <= available {
        full
    } else if task.cleanup_unconfirmed {
        format!("cleanup unconfirmed  {duration}")
    } else {
        let compact = status.strip_suffix(" (exit 0)").unwrap_or(&status);
        format!("{compact}  {duration}")
    };
    let budget = available.saturating_sub(right.width().min(available / 2));
    let label = if label.width() <= budget {
        label
    } else if desc.width() + 2 + id.width() <= budget {
        format!("{desc}  {id}")
    } else {
        desc.to_owned()
    };
    paint_modal_leaf(
        theme,
        (&label, &right),
        selected,
        width,
        None,
        ModalListRowStyle::default(),
        "",
    )
}

pub(crate) fn render(
    theme: ThemePreference,
    frame: &mut Frame<'_>,
    chrome: &mut ModalWindowState,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    state: &TasksState,
) {
    hits.clear();
    if !matches!(state.mode, TasksViewMode::LogPage { error: Some(_), .. }) {
        chrome.error_scroll = None;
    }
    if state.is_list_view() && state.tasks.is_empty() {
        render_empty_modal(
            theme,
            frame,
            chrome,
            "Background Tasks",
            &["No background tasks"],
            &["Esc close"],
        );
        return;
    }
    let area = chrome.available_area.unwrap_or_else(|| frame.area());
    let sizing = ModalSizing::large();
    match &state.mode {
        TasksViewMode::List => {
            let can_stop = state.selected_task().is_some_and(|t| {
                matches!(
                    t.phase,
                    TaskPhase::Starting | TaskPhase::Running | TaskPhase::Draining
                )
            });
            let shortcuts: &[&str] = if can_stop {
                &["↑/↓ select", "Enter log", "x stop", "Esc close"]
            } else {
                &["↑/↓ select", "Enter log", "Esc close"]
            };
            let config = ModalWindowConfig {
                title: "Background Tasks",
                shortcuts,
                sizing,
            };
            let Some(content_area) =
                render_modal_window(theme, frame.buffer_mut(), area, chrome, &config)
            else {
                return;
            };
            render_list_view(theme, frame.buffer_mut(), content_area.content, hits, state);
        }
        TasksViewMode::LogPage {
            owner_session_id,
            task_id,
            page,
            error,
            scroll,
        } => {
            let matched = find_task(state.tasks.as_slice(), owner_session_id.as_deref(), task_id);
            let active = matched
                .map(|t| {
                    matches!(
                        t.phase,
                        TaskPhase::Starting | TaskPhase::Running | TaskPhase::Draining
                    )
                })
                .unwrap_or_else(|| page.as_ref().map(|p| !p.completed).unwrap_or(true));
            let title = match matched.and_then(|t| t.owner_agent_path.as_deref()) {
                Some(path) if !path.is_empty() => format!("Task {task_id} [{path}] Log"),
                _ => format!("Task {task_id} Log"),
            };
            if let Some((_, message)) = error {
                let config = ModalWindowConfig {
                    title: &title,
                    shortcuts: &["↑/↓ scroll", "r retry", "Esc back"],
                    sizing,
                };
                if let Some(areas) =
                    render_modal_window(theme, frame.buffer_mut(), area, chrome, &config)
                {
                    crate::tui::modal_window::render_read_error(
                        theme,
                        frame,
                        chrome,
                        areas.content,
                        "Could not read task log",
                        message,
                    );
                }
                return;
            }
            let mut shortcuts = Vec::with_capacity(5);
            if let Some(page) = page {
                if !page.content.is_empty() {
                    shortcuts.push("↑/↓ scroll");
                }
                if !page.eof {
                    shortcuts.push("n next");
                }
                if page.offset > 0 {
                    shortcuts.push("p prev");
                }
            }
            if active {
                shortcuts.push("x stop");
            }
            shortcuts.push("Esc back");
            let config = ModalWindowConfig {
                title: &title,
                shortcuts: &shortcuts,
                sizing,
            };
            let Some(content_area) =
                render_modal_window(theme, frame.buffer_mut(), area, chrome, &config)
            else {
                return;
            };
            state
                .log_wrap_width
                .set(content_area.content.width as usize);
            render_log_page_view(
                theme,
                frame.buffer_mut(),
                content_area.content,
                task_id,
                page.as_deref(),
                *scroll,
            );
        }
    }
}

fn render_list_view(
    theme: ThemePreference,
    buf: &mut ratatui::buffer::Buffer,
    content: Rect,
    hits: &mut Vec<(usize, Rect, Option<String>)>,
    state: &TasksState,
) {
    if content.width < 5 || content.height == 0 {
        return;
    }
    let width = content.width as usize;

    let mut running = Vec::new();
    let mut draining = Vec::new();
    let mut terminal = Vec::new();

    for (idx, task) in state.tasks.iter().enumerate() {
        match task.phase {
            TaskPhase::Starting | TaskPhase::Running => running.push((idx, task)),
            TaskPhase::Draining => draining.push((idx, task)),
            TaskPhase::Terminal => terminal.push((idx, task)),
        }
    }

    let mut all_lines: Vec<(Option<usize>, Line<'static>)> = Vec::new();
    let mut selected_visual_idx = 0;

    let groups = [
        ("Running", running),
        ("Draining", draining),
        ("Terminal", terminal),
    ];

    for (name, items) in groups {
        if items.is_empty() {
            continue;
        }
        all_lines.push((
            None,
            paint_modal_header(
                theme,
                &format!("{name} ({})", items.len()),
                false,
                false,
                width,
                "",
            ),
        ));
        for (task_idx, task) in items {
            let is_sel = task_idx == state.selected;
            if is_sel {
                selected_visual_idx = all_lines.len();
            }
            all_lines.push((Some(task_idx), paint_task_row(theme, task, is_sel, width)));
        }
    }

    let mut content = content;
    if content.height >= 4 {
        if let Some(task) = state.selected_task() {
            let exemption = if task.detached {
                "detached"
            } else {
                "verification required"
            };
            let observation = if task.delivery.is_some() {
                "delivered"
            } else {
                "undelivered"
            };
            content.height -= 2;
            let mut footer = Rect::new(content.x, content.bottom(), content.width, 1);
            let received = task.phase != TaskPhase::Terminal
                && matches!((&task.provenance, &task.owner_session_id),
                    (Some(origin), Some(owner)) if &origin.origin_session_id != owner);
            let prefix = if received { "result " } else { "" };
            Line::from(format!(
                "{:?} · {exemption} · {prefix}{observation}",
                task.phase
            ))
            .render(footer, buf);
            footer.y += 1;
            if received {
                Line::from(format!("Received · get_task_output · {}", task.id)).render(footer, buf);
            } else {
                Line::from("Wait for completion before relying on task writes.")
                    .render(footer, buf);
            }
        }
    }
    let visible_rows = content.height as usize;
    let mut scroll = if state.selected == 0 {
        0
    } else {
        state.list_scroll.get()
    };
    let max_scroll = all_lines.len().saturating_sub(visible_rows);
    scroll = scroll.min(max_scroll);
    if selected_visual_idx < scroll {
        scroll = selected_visual_idx;
    } else if visible_rows > 0 && selected_visual_idx >= scroll + visible_rows {
        scroll = selected_visual_idx.saturating_sub(visible_rows - 1);
    }
    state.list_scroll.set(scroll);

    for (i, (task_idx, line)) in all_lines
        .into_iter()
        .skip(scroll)
        .take(visible_rows)
        .enumerate()
    {
        let row_area = Rect {
            x: content.x,
            y: content.y + i as u16,
            width: content.width,
            height: 1,
        };
        if let Some(idx) = task_idx {
            hits.push((idx, row_area, None));
        }
        line.render(row_area, buf);
    }
}

fn render_log_page_view(
    theme: ThemePreference,
    buf: &mut ratatui::buffer::Buffer,
    content: Rect,
    task_id: &str,
    page: Option<&TaskLogPage>,
    scroll: usize,
) {
    if content.width < 5 || content.height == 0 {
        return;
    }
    let width = content.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();

    let colors = theme.colors();
    let (r, g, b) = colors.dim;
    let hint = Style::default().fg(ratatui::style::Color::Rgb(r, g, b));
    let (r, g, b) = colors.border_muted;
    let divider = Style::default().fg(ratatui::style::Color::Rgb(r, g, b));
    let Some(page) = page else {
        render_centered_status(
            theme,
            buf,
            content,
            &[&format!("Loading log for task {task_id}...")],
        );
        return;
    };

    let eof_str = if page.eof { "EOF" } else { "more" };
    let range_end = page.offset.saturating_add(page.content.len() as u64);
    lines.push(Line::from(vec![Span::styled(
        format!(
            "Offset {}..{} / {} bytes ({})",
            page.offset, range_end, page.total_log_bytes, eof_str
        ),
        Style::default().add_modifier(Modifier::BOLD),
    )]));

    let mut note_spans = vec![
        Span::styled("Log status: ", hint),
        Span::styled(
            format_log_availability(&page.log_availability),
            Style::default(),
        ),
    ];
    if let LogAvailability::Incomplete(reason) = &page.log_availability {
        note_spans.push(Span::styled(format!(" ({reason})"), hint));
    }
    if let Some(note) = &page.integrity_note {
        note_spans.push(Span::styled(" | Note: ", hint));
        note_spans.push(Span::styled(note.clone(), Style::default()));
    }
    lines.push(Line::from(note_spans));

    lines.push(Line::from(Span::styled("─".repeat(width), divider)));

    if page.content.is_empty() {
        let header = content.height.min(lines.len() as u16);
        let body = Rect::new(
            content.x,
            content.y + header,
            content.width,
            content.height - header,
        );
        render_centered_status(theme, buf, body, &["(no output)"]);
    } else {
        for row in crate::tui::wrap::wrap_display(&page.content, width)
            .into_iter()
            .skip(scroll)
        {
            lines.push(Line::from(row));
        }
    }

    for (i, line) in lines.into_iter().take(content.height as usize).enumerate() {
        let row_area = Rect {
            x: content.x,
            y: content.y + i as u16,
            width: content.width,
            height: 1,
        };
        line.render(row_area, buf);
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers};

    fn page(offset: u64, next_offset: u64, text: &str) -> TaskLogPage {
        TaskLogPage {
            task_id: "t".into(),
            offset,
            next_offset,
            total_log_bytes: 200_000,
            total_stream_bytes: 200_000,
            content: text.into(),
            eof: false,
            completed: true,
            log_availability: LogAvailability::Available,
            integrity_note: None,
        }
    }
    fn context() -> OverlayCtx<'static> {
        OverlayCtx {
            width: 20,
            height: 10,
            page_step: 5,
            queued: &[],
            cwd: std::path::Path::new("/"),
            subagents: &[],
        }
    }
    #[test]
    fn previous_page_uses_actual_utf8_boundaries() {
        let mut state = TasksState::new(vec![]);
        state.mode = TasksViewMode::LogPage {
            owner_session_id: None,
            task_id: "t".into(),
            page: None,
            error: None,
            scroll: 0,
        };
        state.receive_log_page(None, page(0, 65535, "中"));
        state.receive_log_page(None, page(65535, 131070, "中"));
        state.receive_log_page(None, page(131070, 150000, "中"));
        let result = handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            context(),
        );
        assert_eq!(
            result,
            Some(InputEvent::TasksSelectPage {
                owner_session_id: None,
                task_id: "t".into(),
                offset: 65535
            })
        );
        state.receive_log_page(None, page(65535, 131070, "中"));
        let result = handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            context(),
        );
        assert_eq!(
            result,
            Some(InputEvent::TasksSelectPage {
                owner_session_id: None,
                task_id: "t".into(),
                offset: 0
            })
        );
    }
    #[test]
    fn long_log_lines_wrap_and_scroll_to_tail() {
        let mut state = TasksState::new(vec![]);
        state.mode = TasksViewMode::LogPage {
            owner_session_id: None,
            task_id: "t".into(),
            page: None,
            error: None,
            scroll: 0,
        };
        state.log_wrap_width.set(20);
        state.receive_log_page(None, page(0, 60, &format!("{}TAILMARK", "a".repeat(60))));
        for _ in 0..3 {
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                context(),
            );
        }
        let TasksViewMode::LogPage { page, scroll, .. } = &state.mode else {
            panic!("log view");
        };
        assert_eq!(*scroll, 3);
        let area = Rect::new(0, 0, 20, 8);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        render_log_page_view(
            ThemePreference::Oscura,
            &mut buf,
            area,
            "t",
            page.as_deref(),
            *scroll,
        );
        let rendered: String = buf.content.iter().map(|cell| cell.symbol()).collect();
        assert!(rendered.contains("TAILMARK"), "{rendered}");
    }

    fn task_snap(id: &str, phase: TaskPhase) -> TaskRecordSnapshot {
        TaskRecordSnapshot {
            provenance: None,
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: id.into(),
            tool_call_id: None,
            owner_session_id: None,
            owner_agent_path: None,
            command: format!("cmd {id}"),
            description: None,
            cwd: None,
            started_at_ms: 1000,
            finished_at_ms: (phase == TaskPhase::Terminal).then_some(2000),
            phase,
            termination: (phase == TaskPhase::Terminal).then_some(TerminationReason::Exited(0)),
            cleanup_unconfirmed: false,
            output_drain_incomplete: false,
            log_availability: LogAvailability::Available,
            output_bytes: 128,
            tail_preview: String::new(),
            delivery: None,
            needs_model_delivery: false,
            origin_branch_active: true,
        }
    }

    #[test]
    fn task_names_and_distinct_suffixes_survive_a_narrow_list() {
        let mut task = task_snap(
            "b-01a278f7-cbcf-77d1-887d-3841cb0f0642",
            TaskPhase::Terminal,
        );
        task.description = Some("Wait job 0".into());
        let row = |task: &TaskRecordSnapshot| {
            paint_task_row(ThemePreference::Oscura, task, true, 54).to_string()
        };
        for width in 20..100 {
            let line = paint_task_row(ThemePreference::Oscura, &task, true, width).to_string();
            assert!(
                !line.contains("b-") || line.contains("b-…cb0f0642"),
                "{width}: {line}"
            );
            assert!(
                !line.contains('[') || line.contains("[/root]"),
                "{width}: {line}"
            );
        }
        let first = row(&task);
        assert!(
            first.contains("Wait job 0") && first.contains("completed  1s"),
            "{first}"
        );
        assert!(first.contains("b-…cb0f0642"), "{first}");
        task.id = "b-01a278f7-cfc1-7ba1-b3f5-7c52f3ffce02".into();
        task.description = Some("  ".into());
        task.command = "sleep 4".into();
        let second = row(&task);
        assert!(
            second.contains("sleep 4") && second.contains("b-…f3ffce02"),
            "{second}"
        );
    }

    #[tokio::test]
    async fn bg_p1_b04_handoff_notice_failure_keeps_task_status_and_query_visible() {
        let child = Arc::new(tools::TaskRegistry::new());
        let parent = Arc::new(tools::TaskRegistry::new());
        child.set_owner_session_id("child");
        parent.set_owner_session_id("parent");
        let directory = Arc::new(tools::TaskDirectory::default());
        let from = tools::OwnerKey {
            session_id: "child".into(),
            generation: 1,
        };
        let to = tools::OwnerKey {
            session_id: "parent".into(),
            generation: 1,
        };
        directory.bind(from.clone(), Some(to.session_id.clone()), &child);
        directory.bind(to.clone(), None, &parent);
        let id = child.register_reserved(
            child
                .reserve_capacity()
                .unwrap()
                .with_origin(tools::TaskOriginRef {
                    origin_session_id: "child".into(),
                    origin_agent_path: "/root/child".into(),
                    started_turn_id: "launch".into(),
                    generation: 1,
                }),
            "service".into(),
            0,
            Default::default(),
            None,
        );
        let transfer = directory
            .reserve_transfer(std::slice::from_ref(&id), &from, &to)
            .unwrap();
        transfer.prepare().await.unwrap();
        transfer
            .commit_at(&child, child.versioned_records().0, || true)
            .unwrap();
        let receipt = parent.pending_handoff_notices("parent").pop().unwrap();
        assert!(parent.try_handoff_notice(&receipt, || false));
        assert!(!parent.try_handoff_notice(&receipt, || false));
        let state = TasksState::new(parent.record_snapshots());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 32)).unwrap();
        let mut chrome = ModalWindowState::new();
        let mut hits = Vec::new();
        terminal
            .draw(|frame| {
                render(
                    ThemePreference::Oscura,
                    frame,
                    &mut chrome,
                    &mut hits,
                    &state,
                )
            })
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        for expected in [
            "Handoff notice failed",
            "Running",
            "result undelivered",
            "get_task_output",
            &id,
            "x stop",
        ] {
            assert!(screen.contains(expected), "{expected}: {screen}");
        }
        parent
            .commit_terminal(&id, TerminationReason::Exited(0), false, false, None)
            .unwrap();
    }

    #[test]
    fn tasks_list_shortcut_hides_stop_on_terminal_and_records_row_hits() {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 16)).unwrap();
        let mut chrome = ModalWindowState::new();
        let mut hits = Vec::new();
        let mut state = TasksState::new(vec![
            task_snap("run-1", TaskPhase::Running),
            task_snap("done-1", TaskPhase::Terminal),
        ]);

        // Running selected -> shows "x stop" and records 2 task row hits (headers excluded).
        terminal
            .draw(|f| render(ThemePreference::Oscura, f, &mut chrome, &mut hits, &state))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("x stop"), "{screen}");
        assert!(
            screen.contains("verification required") && screen.contains("undelivered"),
            "{screen}"
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, 0);
        assert_eq!(hits[1].0, 1);

        // Select Terminal -> hides "x stop".
        state.selected = 1;
        state.tasks[1].detached = true;
        terminal
            .draw(|f| render(ThemePreference::Oscura, f, &mut chrome, &mut hits, &state))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!screen.contains("x stop"), "{screen}");
        assert!(
            screen.contains("detached") && screen.contains("Wait for completion"),
            "{screen}"
        );
    }
}
