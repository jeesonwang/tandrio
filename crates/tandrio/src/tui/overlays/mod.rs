pub(crate) mod changes;
pub(crate) mod context;
pub(crate) mod copy;
pub(crate) mod detail_list;
pub(crate) mod effort;
pub(crate) mod fork;
pub(crate) mod help;
pub(crate) mod mcps;
pub(crate) mod model;
pub(crate) mod permission;
pub(crate) mod permissions;
pub(crate) mod prompt_history;
pub(crate) mod question;
pub(crate) mod queue;
pub(crate) mod rename;
pub(crate) mod resume;
pub(crate) mod rewind;
pub(crate) mod roles;
pub(crate) mod session_confirm;
pub(crate) mod settings;
mod setup;
pub(crate) mod skills;
pub(crate) mod status;
pub(crate) mod subagents;
pub(crate) mod tasks;

use std::collections::BTreeSet;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::Line;

use super::modal_list::{ModalListState, VisibleRow};
use super::modal_window::{
    modal_list_row_line_with, ModalListRowKind, ModalListRowStyle, ModalSizing, ModalWindowState,
};
use crate::config::ThemePreference;
use crate::settings_menu::SettingsSnapshot;
use crate::tui::clipboard::CopyKind;
use crate::ui::{InputEvent, OverlayAck, OverlayKind, OverlayOpen, OverlayRefresh};
use shell::QueuedPromptView;

pub(crate) use changes::ChangesState;
pub(crate) use context::ContextPanel;
pub(crate) use copy::CopyState;
pub(crate) use detail_list::{DetailListKind, DetailListState};
pub(crate) use effort::EffortState;
pub(crate) use fork::ForkState;
pub(crate) use help::HelpState;
pub(crate) use mcps::McpsState;
pub(crate) use model::ModelState;
pub(crate) use permissions::PermissionsState;
pub(crate) use queue::QueueState;
pub(crate) use rename::RenameState;
pub(crate) use resume::ResumeState;
pub(crate) use rewind::RewindState;
use session_confirm::{SessionAction, SessionConfirmState};
pub(crate) use skills::SkillsState;
pub(crate) use subagents::SubagentsState;
pub(crate) use tasks::TasksState;

pub(crate) fn list_shortcuts<'a>(
    list: &ModalListState,
    labels: &[&'a str],
    scrollable: bool,
) -> Vec<&'a str> {
    labels
        .iter()
        .copied()
        .filter(|label| *label != "PgUp/PgDn details" || scrollable)
        .map(|label| {
            if label == "Esc close" && !list.query.is_empty() {
                "Esc clear"
            } else {
                label
            }
        })
        .collect()
}

fn grouped_list_footer<'a>(
    area: Rect,
    list: &ModalListState,
    rows: &[VisibleRow],
    labels: &[&'a str],
    scrollable: bool,
) -> (Vec<&'a str>, ModalSizing) {
    let sizing = ModalSizing::large();
    if list.search_active || rows.is_empty() {
        return (search_shortcuts(!rows.is_empty()).to_vec(), sizing);
    }
    let mut shortcuts = list_shortcuts(list, labels, scrollable);
    if !list.query.is_empty() && rows.get(list.selected).is_some_and(VisibleRow::is_header) {
        // Filtered headers only support navigation and list-wide actions.
        shortcuts.retain(|label| matches!(*label, "↑/↓ select" | "Ctrl+R reload" | "Esc clear"));
    }
    // Callers can hide row-specific actions. Keep the viewport used for paging.
    (shortcuts, sizing.reserve_shortcuts(area, labels))
}

pub(crate) fn search_shortcuts(has_results: bool) -> &'static [&'static str] {
    if has_results {
        SEARCH_MODAL_SHORTCUTS
    } else {
        &["Esc clear"]
    }
}

pub(crate) const SEARCH_MODAL_SHORTCUTS: &[&str] = &["↓ results", "Esc clear"];

/// A short card can show Cancel before there is room for the warning
/// and action. Navigation, explicit yes and Enter have distinct boundaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ConfirmationPaint {
    pub card_at: Option<std::time::Instant>,
    pub action_at: Option<std::time::Instant>,
    pub selected_at: Option<std::time::Instant>,
}

#[derive(Clone, Copy)]
pub(crate) struct OverlayCtx<'a> {
    pub width: u16,
    pub height: u16,
    pub page_step: i32,
    pub queued: &'a [QueuedPromptView],
    pub cwd: &'a Path,
    pub subagents: &'a [tools::AgentSnapshot],
}

pub(crate) struct OverlayLayout {
    pub prompt_history_rows: usize,
    pub copy_rows: usize,
    pub effort_rows: usize,
    pub permissions_rows: usize,
    pub fork_rows: usize,
    pub rename_rows: usize,
    pub rewind_rows: usize,
    pub session_confirm_rows: usize,
}

pub(crate) struct OverlayHost {
    pub help: Option<HelpState>,
    pub resume: Option<ResumeState>,
    pub prompt_history: Option<prompt_history::PromptHistory>,
    pub mcps: Option<McpsState>,
    pub skills: Option<SkillsState>,
    pub copy: Option<CopyState>,
    pub detail_list: Option<DetailListState>,
    pub subagents: Option<SubagentsState>,
    pub agents: Option<roles::RolesOverlayState>,
    pub last_opened_subagent_session_id: Option<String>,
    pub model: Option<ModelState>,
    pub effort: Option<EffortState>,
    pub permissions: Option<PermissionsState>,
    pub fork: Option<ForkState>,
    pub rename: Option<RenameState>,
    pub queue: Option<QueueState>,
    pub(crate) queue_scroll: usize,
    pub(crate) queue_visible: usize,
    pub(crate) queue_yielded: bool,
    pub queue_prev_len: usize,
    pub rewind: Option<RewindState>,
    pub rewind_preview: shell::RewindPreview,
    pub session_confirm: Option<SessionConfirmState>,
    pub settings: Option<std::sync::Arc<SettingsSnapshot>>,
    pub tasks: Option<TasksState>,
    pub changes: Option<ChangesState>,
    pub modal_list: ModalListState,
    pub modal_chrome: ModalWindowState,
    clipboard_copy: Option<(CopyKind, String)>,
}

impl Default for OverlayHost {
    fn default() -> Self {
        Self {
            help: None,
            resume: None,
            prompt_history: None,
            mcps: None,
            skills: None,
            copy: None,
            detail_list: None,
            subagents: None,
            agents: None,
            last_opened_subagent_session_id: None,
            model: None,
            effort: None,
            permissions: None,
            fork: None,
            rename: None,
            queue: None,
            queue_scroll: 0,
            queue_visible: 0,
            queue_yielded: false,
            queue_prev_len: 0,
            rewind: None,
            rewind_preview: Default::default(),
            session_confirm: None,
            settings: None,
            tasks: None,
            changes: None,
            modal_list: ModalListState::new(),
            modal_chrome: ModalWindowState::new(),
            clipboard_copy: None,
        }
    }
}

impl OverlayHost {
    pub(crate) fn rewind_blocked(&self) -> bool {
        self.rewind
            .as_ref()
            .and_then(RewindState::target)
            .is_some_and(|target| self.rewind_preview.blocked(target))
    }

    pub(crate) fn rewind_warning(&self) -> Option<&'static str> {
        let target = self.rewind.as_ref()?.target()?;
        if self.rewind_preview.blocked(target) {
            return Some("Wait for subagents to finish");
        }
        match (
            self.rewind_preview.last_subagent >= Some(target),
            self.rewind_preview.has_active_tasks()
                || self.rewind_preview.last_background >= Some(target),
        ) {
            (true, true) => Some("Keeps background + subagent edits"),
            (true, false) => Some("Keeps subagent edits"),
            (false, true) => Some("Keeps background task edits"),
            (false, false) => None,
        }
    }

    fn open_details(&mut self, kind: DetailListKind) -> OverlayAck {
        self.modal_list = ModalListState::new();
        self.modal_chrome = ModalWindowState::new();
        self.detail_list = Some(DetailListState::new(kind));
        OverlayAck::Hosted
    }

    pub fn open(&mut self, cmd: OverlayOpen) -> OverlayAck {
        match cmd {
            OverlayOpen::Help { session_id } => {
                self.help = Some(HelpState { session_id });
                self.modal_list = ModalListState::new();
                self.modal_chrome = ModalWindowState::new();
                OverlayAck::Hosted
            }
            OverlayOpen::Resume {
                generation,
                scanning,
                entries,
            } => {
                self.resume = Some(ResumeState::new(generation, scanning, entries));
                self.modal_list = ModalListState::new();
                self.modal_chrome = ModalWindowState::new();
                OverlayAck::Hosted
            }
            OverlayOpen::Mcps { servers } => {
                self.mcps = Some(McpsState {
                    setup: Default::default(),
                    servers,
                    expanded: BTreeSet::new(),
                    read_only: false,
                });
                self.modal_list = ModalListState::new();
                self.modal_chrome = ModalWindowState::new();
                OverlayAck::Hosted
            }
            OverlayOpen::Skills { items } => {
                self.skills = Some(SkillsState {
                    setup: Default::default(),
                    items,
                    read_only: false,
                    input_since: Some(std::time::Instant::now()),
                });
                self.modal_list = ModalListState::new();
                self.modal_chrome = ModalWindowState::new();
                OverlayAck::Hosted
            }
            OverlayOpen::Copy { items } => {
                self.copy = if items.is_empty() {
                    None
                } else {
                    Some(CopyState { items, selected: 0 })
                };
                OverlayAck::Hosted
            }
            OverlayOpen::Status { lines } => self.open_details(DetailListKind::Status(lines)),
            OverlayOpen::Worktrees { lines } => self.open_details(DetailListKind::Worktrees(lines)),
            OverlayOpen::Context { report } => {
                self.open_details(DetailListKind::Context(ContextPanel::new(report)))
            }
            OverlayOpen::Subagents => {
                self.subagents = Some(SubagentsState::with_last_opened(
                    self.last_opened_subagent_session_id.clone(),
                ));
                OverlayAck::Hosted
            }
            OverlayOpen::Agents { roles } => {
                self.agents = Some(roles::RolesOverlayState::new(roles));
                self.modal_list = ModalListState::new();
                self.modal_chrome = ModalWindowState::new();
                OverlayAck::Hosted
            }
            OverlayOpen::Model {
                current,
                small,
                entries,
            } => {
                self.modal_list = ModalListState::new();
                self.modal_chrome = ModalWindowState::new();
                let selected = entries
                    .iter()
                    .position(|entry| entry.token == current)
                    .unwrap_or(0);
                self.model = Some(ModelState {
                    detail_scroll: None,
                    current,
                    small,
                    entries,
                    selected,
                });
                OverlayAck::Hosted
            }
            OverlayOpen::Effort { current, levels } => {
                let selected = levels
                    .iter()
                    .position(|level| level == &current)
                    .unwrap_or(0);
                self.effort = Some(EffortState {
                    current,
                    levels,
                    selected,
                });
                OverlayAck::Hosted
            }
            OverlayOpen::Permissions {
                current,
                configured,
            } => {
                self.permissions = Some(PermissionsState::new(current, configured));
                OverlayAck::Hosted
            }
            OverlayOpen::Fork { kind, title, dirty } => {
                self.fork = Some(ForkState::new(kind, title, dirty));
                OverlayAck::Hosted
            }
            OverlayOpen::Rename { initial } => {
                let cursor = initial.len();
                let mut state = RenameState {
                    buffer: initial,
                    cursor,
                };
                state.clamp_cursor();
                self.rename = Some(state);
                OverlayAck::Hosted
            }
            OverlayOpen::Queue => {
                if let Some(pane) = self.queue.as_mut() {
                    pane.focused = true;
                    self.queue_yielded = false;
                } else {
                    self.queue = Some(QueueState {
                        selected: 0,
                        focused: true,
                    });
                }
                OverlayAck::Hosted
            }
            OverlayOpen::RewindPicker { points } => {
                self.rewind = RewindState::picker(points);
                OverlayAck::Hosted
            }
            OverlayOpen::RewindConfirm { target, preview } => {
                self.rewind = Some(RewindState::confirm(target, preview));
                OverlayAck::Hosted
            }
            OverlayOpen::Delete => {
                self.session_confirm = Some(SessionConfirmState::new(SessionAction::Delete));
                OverlayAck::Hosted
            }
            OverlayOpen::NewSessionConfirm(choice) => {
                self.session_confirm = Some(SessionConfirmState::new(SessionAction::New(choice)));
                OverlayAck::Hosted
            }
            OverlayOpen::Settings { snapshot } => {
                self.settings = Some(std::sync::Arc::new(snapshot));
                self.modal_list = ModalListState::new();
                self.modal_chrome = ModalWindowState::new();
                OverlayAck::Hosted
            }
            OverlayOpen::Tasks { tasks } => {
                self.tasks = Some(TasksState::new(tasks));
                self.modal_list = ModalListState::new();
                self.modal_chrome = ModalWindowState::new();
                OverlayAck::Hosted
            }
            OverlayOpen::Changes => {
                self.changes = Some(ChangesState::default());
                self.modal_list = ModalListState::new();
                self.modal_chrome = ModalWindowState::new();
                OverlayAck::Hosted
            }
        }
    }

    pub fn refresh(&mut self, cmd: OverlayRefresh, ctx: OverlayCtx<'_>) -> OverlayAck {
        match cmd {
            OverlayRefresh::Mcps { servers } => {
                if !servers.is_empty() {
                    self.modal_chrome.error_scroll = None;
                    self.modal_chrome.setup_review_visible = false;
                }
                mcps::refresh(
                    &mut self.mcps,
                    &mut self.modal_list,
                    servers,
                    ctx.width,
                    ctx.height,
                );
                OverlayAck::Hosted
            }
            OverlayRefresh::Skills { items } => {
                if !items.is_empty() {
                    self.modal_chrome.error_scroll = None;
                    self.modal_chrome.setup_review_visible = false;
                }
                skills::refresh(
                    &mut self.skills,
                    &mut self.modal_list,
                    items,
                    ctx.width,
                    ctx.height,
                );
                OverlayAck::Hosted
            }
            OverlayRefresh::Resume(update) => {
                if let Some(state) = self.resume.as_mut() {
                    resume::apply_update(
                        state,
                        &mut self.modal_list,
                        &mut self.modal_chrome,
                        update,
                        ctx.width,
                        ctx.height,
                    );
                }
                OverlayAck::Hosted
            }
            OverlayRefresh::Model {
                current,
                small,
                entries,
            } => {
                if let Some(state) = self.model.as_mut() {
                    let prev_token = state
                        .entries
                        .get(state.selected)
                        .map(|entry| entry.token.clone());
                    state.current = current;
                    state.small = small;
                    state.entries = entries;
                    if state.entries.is_empty() {
                        state.selected = 0;
                        state.detail_scroll = None;
                    } else {
                        state.selected = prev_token
                            .and_then(|tok| state.entries.iter().position(|e| e.token == tok))
                            .unwrap_or_else(|| state.selected.min(state.entries.len() - 1));
                    }
                }
                OverlayAck::Hosted
            }
            OverlayRefresh::Settings { snapshot } => {
                if let Some(old) = &self.settings {
                    settings::refresh_selection(old, &snapshot, &mut self.modal_list);
                }
                self.settings = Some(std::sync::Arc::new(snapshot));
                OverlayAck::Hosted
            }
            OverlayRefresh::Tasks { tasks } => {
                if let Some(state) = self.tasks.as_mut() {
                    state.refresh_tasks(tasks);
                }
                OverlayAck::Hosted
            }
            OverlayRefresh::TaskLogError {
                owner_session_id,
                task_id,
                offset,
                message,
            } => {
                if let Some(state) = self.tasks.as_mut() {
                    state.receive_log_error(owner_session_id, task_id, offset, message);
                }
                OverlayAck::Hosted
            }
            OverlayRefresh::TaskLogPage {
                owner_session_id,
                page,
            } => {
                if let Some(state) = self.tasks.as_mut() {
                    state.receive_log_page(owner_session_id, page);
                }
                OverlayAck::Hosted
            }
        }
    }

    pub fn close(&mut self, kind: OverlayKind) {
        if (matches!(
            kind,
            OverlayKind::Status | OverlayKind::Worktrees | OverlayKind::Context
        ) && !self.is_open(kind))
            || (kind == OverlayKind::Agents && self.agents.is_none())
            || (kind == OverlayKind::Changes && self.changes.is_none())
        {
            return;
        }
        match kind {
            OverlayKind::Help => self.help = None,
            OverlayKind::Resume => self.resume = None,
            OverlayKind::Mcps => self.mcps = None,
            OverlayKind::Skills => self.skills = None,
            OverlayKind::Copy => self.copy = None,
            OverlayKind::Status | OverlayKind::Worktrees | OverlayKind::Context => {
                self.detail_list = None
            }
            OverlayKind::Subagents => self.subagents = None,
            OverlayKind::Agents => self.agents = None,
            OverlayKind::Model => self.model = None,
            OverlayKind::Effort => self.effort = None,
            OverlayKind::Permissions => self.permissions = None,
            OverlayKind::Fork => self.fork = None,
            OverlayKind::Rename => self.rename = None,
            OverlayKind::Queue => self.hide_queue(),
            OverlayKind::Rewind => {
                self.rewind = None;
                self.rewind_preview = Default::default();
            }
            OverlayKind::Delete | OverlayKind::NewSessionConfirm => {
                if self.is_open(kind) {
                    self.session_confirm = None;
                }
            }
            OverlayKind::Settings => self.settings = None,
            OverlayKind::Tasks => self.tasks = None,
            OverlayKind::Changes => self.changes = None,
        }
        if matches!(
            kind,
            OverlayKind::Help
                | OverlayKind::Resume
                | OverlayKind::Status
                | OverlayKind::Worktrees
                | OverlayKind::Context
                | OverlayKind::Model
                | OverlayKind::Mcps
                | OverlayKind::Skills
                | OverlayKind::Agents
                | OverlayKind::Settings
                | OverlayKind::Tasks
                | OverlayKind::Changes
        ) {
            self.modal_list = ModalListState::new();
            self.modal_chrome = ModalWindowState::new();
        }
    }

    pub fn close_all(&mut self) {
        self.help = None;
        self.resume = None;
        self.prompt_history = None;
        self.mcps = None;
        self.skills = None;
        self.copy = None;
        self.detail_list = None;
        self.subagents = None;
        self.agents = None;
        self.model = None;
        self.effort = None;
        self.permissions = None;
        self.fork = None;
        self.rename = None;
        self.hide_queue();
        self.rewind = None;
        self.rewind_preview = Default::default();
        self.session_confirm = None;
        self.settings = None;
        self.tasks = None;
        self.changes = None;
        self.modal_list = ModalListState::new();
        self.modal_chrome = ModalWindowState::new();
    }

    pub fn queue_focused(&self) -> bool {
        !self.queue_yielded && self.queue.as_ref().is_some_and(|pane| pane.focused)
    }

    pub(crate) fn queue_painted(&self) -> bool {
        self.queue.is_some() && !self.queue_yielded
    }

    pub fn queue_list_rows(&self, queued_len: usize) -> u16 {
        if !self.queue_painted() {
            return 0;
        }
        queue::list_height(queued_len, self.queue_focused())
    }

    pub fn hide_queue(&mut self) {
        self.queue = None;
        self.queue_yielded = false;
        self.queue_prev_len = 0;
        self.queue_scroll = 0;
        self.queue_visible = 0;
    }

    pub(crate) fn queue_page_step(&self) -> i32 {
        if self.queue_visible == 0 {
            1
        } else {
            self.queue_visible.min(queue::QUEUE_WINDOW) as i32
        }
    }

    pub(crate) fn reveal_queue(&mut self) {
        if self.queue_visible == 0 {
            return;
        }
        let Some(selected) = self.queue.as_ref().map(|pane| pane.selected) else {
            return;
        };
        self.queue_scroll =
            queue::reveal_queue_scroll(self.queue_scroll, selected, self.queue_visible);
    }

    pub fn unfocus_queue(&mut self) {
        if let Some(pane) = self.queue.as_mut() {
            pane.focused = false;
        }
    }

    pub fn yield_queue(&mut self) {
        self.unfocus_queue();
        self.suspend_queue();
    }

    pub(crate) fn suspend_queue(&mut self) {
        if self.queue.is_some() {
            self.queue_yielded = true;
        }
    }

    pub fn restore_yielded_queue(&mut self) {
        if self.queue_yielded && self.queue.is_some() {
            self.queue_yielded = false;
        }
    }

    pub fn is_open(&self, kind: OverlayKind) -> bool {
        match kind {
            OverlayKind::Help => self.help.is_some(),
            OverlayKind::Resume => self.resume.is_some(),
            OverlayKind::Mcps => self.mcps.is_some(),
            OverlayKind::Skills => self.skills.is_some(),
            OverlayKind::Copy => self.copy.is_some(),
            OverlayKind::Status | OverlayKind::Worktrees | OverlayKind::Context => self
                .detail_list
                .as_ref()
                .is_some_and(|state| state.overlay_kind() == kind),
            OverlayKind::Subagents => self.subagents.is_some(),
            OverlayKind::Agents => self.agents.is_some(),
            OverlayKind::Model => self.model.is_some(),
            OverlayKind::Effort => self.effort.is_some(),
            OverlayKind::Permissions => self.permissions.is_some(),
            OverlayKind::Fork => self.fork.is_some(),
            OverlayKind::Rename => self.rename.is_some(),
            OverlayKind::Queue => self.queue.is_some(),
            OverlayKind::Rewind => self.rewind.is_some(),
            OverlayKind::Delete | OverlayKind::NewSessionConfirm => self
                .session_confirm
                .as_ref()
                .is_some_and(|s| s.kind() == kind),
            OverlayKind::Settings => self.settings.is_some(),
            OverlayKind::Tasks => self.tasks.is_some(),
            OverlayKind::Changes => self.changes.is_some(),
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, ctx: OverlayCtx<'_>) -> Option<InputEvent> {
        if let Some(confirm) = self.session_confirm.as_mut() {
            let event = session_confirm::handle_key(confirm, key, ctx);
            if event.is_some() {
                self.session_confirm = None;
            }
            return event;
        }
        if self.rewind.is_some() {
            let blocked = self.rewind_blocked();
            let event = rewind::handle_key(self.rewind.as_mut().unwrap(), key, ctx, blocked);
            if matches!(
                event,
                Some(InputEvent::RewindConfirm { .. } | InputEvent::RewindCancel)
            ) {
                self.rewind = None;
                self.rewind_preview = Default::default();
            }
            return event;
        }
        if self
            .modal_chrome
            .error_scroll
            .as_mut()
            .is_some_and(|scroll| scroll.handle_key(key.code))
        {
            return None;
        }
        if self.tasks.is_some() {
            let was_list = self.tasks.as_ref().is_some_and(|s| s.is_list_view());
            let event = tasks::handle_key(self.tasks.as_mut().unwrap(), key, ctx);
            if matches!(key.code, KeyCode::Esc) && was_list {
                self.close(OverlayKind::Tasks);
            }
            return event;
        }
        if self.resume.is_some() {
            let esc_closes = matches!(key.code, KeyCode::Esc)
                && !self.modal_list.search_active
                && self.modal_list.query.is_empty()
                && !self
                    .resume
                    .as_ref()
                    .is_some_and(|state| state.pending_delete);
            let event = resume::handle_key(
                self.resume.as_mut().unwrap(),
                key,
                ctx,
                &mut self.modal_list,
                &mut self.modal_chrome,
            );
            if esc_closes {
                self.close(OverlayKind::Resume);
            }
            return event;
        }
        if self.help.is_some() {
            let esc_closes = matches!(key.code, KeyCode::Esc)
                && !self.modal_list.search_active
                && self.modal_list.query.is_empty();
            let event = help::handle_key(
                self.help.as_mut().unwrap(),
                key,
                ctx,
                &mut self.modal_list,
                &mut self.modal_chrome,
            );
            if esc_closes {
                self.close(OverlayKind::Help);
            }
            return event;
        }
        if let Some(snapshot) = self.settings.clone() {
            let esc_closes = self.modal_list.setting_picker.is_none()
                && matches!(key.code, KeyCode::Esc)
                && !self.modal_list.search_active
                && self.modal_list.query.is_empty();
            let event = settings::handle_key_at(
                &snapshot,
                key,
                &mut self.modal_list,
                &mut self.modal_chrome,
                ctx.width,
                ctx.height,
            );
            if esc_closes {
                self.close(OverlayKind::Settings);
            }
            return event;
        }
        if let Some(state) = self.mcps.as_mut() {
            if state.servers.is_empty() && !state.read_only && !state.setup.closes(key.code, ctx) {
                return state.setup.handle_key(
                    setup::Kind::Mcp,
                    key,
                    ctx,
                    &mut self.modal_list,
                    &mut self.modal_chrome,
                );
            }
            let esc_closes = matches!(key.code, KeyCode::Esc)
                && (state.servers.is_empty()
                    || (!self.modal_list.search_active && self.modal_list.query.is_empty()));
            let event = mcps::handle_key(
                state,
                key,
                ctx,
                &mut self.modal_list,
                &mut self.modal_chrome,
            );
            if esc_closes {
                self.close(OverlayKind::Mcps);
            }
            return event;
        }
        if let Some(state) = self.skills.as_mut() {
            if state.items.is_empty() && !state.read_only && !state.setup.closes(key.code, ctx) {
                return state.setup.handle_key(
                    setup::Kind::Skill,
                    key,
                    ctx,
                    &mut self.modal_list,
                    &mut self.modal_chrome,
                );
            }
            let esc_closes = matches!(key.code, KeyCode::Esc)
                && (state.items.is_empty()
                    || (!self.modal_list.search_active && self.modal_list.query.is_empty()));
            let event = skills::handle_key(
                state,
                key,
                ctx,
                &mut self.modal_list,
                &mut self.modal_chrome,
            );
            if esc_closes {
                self.close(OverlayKind::Skills);
            }
            return event;
        }
        if self.copy.is_some() {
            let blocked = overlay_blocks_modified_char(&key);
            let close = !blocked && matches!(key.code, KeyCode::Esc | KeyCode::Enter);
            let event = copy::handle_key(
                self.copy.as_mut().unwrap(),
                key,
                ctx,
                &mut self.clipboard_copy,
            );
            if close {
                self.copy = None;
            }
            return event;
        }
        if self.subagents.is_some() {
            let blocked = overlay_blocks_modified_char(&key);
            let event = subagents::handle_key(self.subagents.as_mut().unwrap(), key, ctx);
            if !blocked && matches!(key.code, KeyCode::Esc) {
                self.subagents = None;
            }
            return event;
        }
        if let Some(agents) = self.agents.as_mut() {
            if agents.handle_key(key, ctx.page_step) {
                self.close(OverlayKind::Agents);
            }
            return None;
        }
        if let Some(state) = &mut self.detail_list {
            let close = !overlay_blocks_modified_char(&key)
                && key.code == KeyCode::Esc
                && (matches!(state.kind, DetailListKind::Context(_)) || !state.expanded);
            let kind = state.overlay_kind();
            let event = detail_list::handle_key(state, key, ctx, &mut self.clipboard_copy);
            if close {
                self.close(kind);
            }
            return event;
        }
        if let Some(state) = &mut self.model {
            let (event, close) = model::handle_key(state, &mut self.modal_list, key, ctx);
            if close {
                self.close(OverlayKind::Model);
            }
            return event;
        }
        if self.effort.is_some() {
            let blocked = overlay_blocks_modified_char(&key);
            let close_current = !blocked
                && matches!(key.code, KeyCode::Enter)
                && self.effort.as_ref().is_some_and(effort::is_current);
            let event = effort::handle_key(self.effort.as_mut().unwrap(), key, ctx);
            if (!blocked && matches!(key.code, KeyCode::Esc)) || close_current {
                self.effort = None;
            }
            return event;
        }
        if self.permissions.is_some() {
            let blocked = overlay_blocks_modified_char(&key);
            let close_current = !blocked
                && matches!(key.code, KeyCode::Enter)
                && self
                    .permissions
                    .as_ref()
                    .is_some_and(permissions::is_current);
            let event = permissions::handle_key(self.permissions.as_mut().unwrap(), key, ctx);
            if (!blocked && matches!(key.code, KeyCode::Esc)) || close_current {
                self.permissions = None;
            }
            return event;
        }
        if self.fork.is_some() {
            let event = fork::handle_key(self.fork.as_mut().unwrap(), key, ctx);
            if matches!(
                event,
                Some(InputEvent::ForkConfirm { .. } | InputEvent::ForkCancel)
            ) {
                self.fork = None;
            }
            return event;
        }
        if self.rename.is_some() {
            let blocked = overlay_blocks_modified_char(&key);
            let event = rename::handle_key(self.rename.as_mut().unwrap(), key, ctx);
            let close = !blocked
                && (matches!(key.code, KeyCode::Esc)
                    || (matches!(key.code, KeyCode::Enter) && event.is_none()));
            if close {
                self.rename = None;
            }
            return event;
        }
        if self.queue.is_some() {
            let blocked = overlay_blocks_modified_char(&key);
            if !blocked
                && matches!(key.code, KeyCode::Down)
                && !key.modifiers.contains(KeyModifiers::CONTROL)
                && self
                    .queue
                    .as_ref()
                    .is_some_and(|pane| pane.selected == ctx.queued.len().saturating_sub(1))
            {
                self.reveal_queue();
                if let Some(pane) = self.queue.as_mut() {
                    pane.focused = false;
                }
                return None;
            }
            let event = queue::handle_key(self.queue.as_mut().unwrap(), key, ctx);
            if !blocked
                && (matches!(key.code, KeyCode::Esc)
                    || matches!(
                        event,
                        Some(
                            InputEvent::QueueBeginEdit(_)
                                | InputEvent::QueueSteer(_)
                                | InputEvent::QueueTake(_)
                        )
                    ))
            {
                self.unfocus_queue();
            }
            return event;
        }
        None
    }

    pub fn take_clipboard_copy(&mut self) -> Option<(CopyKind, String)> {
        self.clipboard_copy.take()
    }

    pub(crate) fn editing_setup(&self) -> bool {
        self.mcps.as_ref().is_some_and(|state| {
            state.servers.is_empty() && !state.read_only && state.setup.editing()
        }) || self.skills.as_ref().is_some_and(|state| {
            state.items.is_empty() && !state.read_only && state.setup.editing()
        })
    }

    pub fn push_query_chars(&mut self, chars: impl IntoIterator<Item = char>, ctx: OverlayCtx<'_>) {
        if let Some(state) = self.resume.as_mut() {
            resume::push_query_chars(state, chars, ctx, &mut self.modal_list);
        } else if let Some(state) = self.help.as_mut() {
            help::push_help_query_chars(state, chars, ctx, &mut self.modal_list);
        } else if let Some(snapshot) = self.settings.clone() {
            settings::push_query_chars(&snapshot, chars, ctx, &mut self.modal_list);
        } else if let Some(state) = self.skills.as_mut() {
            if state.items.is_empty() && !state.read_only {
                state.setup.paste(chars.into_iter(), ctx);
            } else {
                skills::push_query_chars(state, chars, ctx, &mut self.modal_list);
            }
        } else if let Some(state) = self.mcps.as_mut() {
            if state.servers.is_empty() && !state.read_only {
                state.setup.paste(chars.into_iter(), ctx);
            } else {
                mcps::push_query_chars(state, chars, ctx, &mut self.modal_list);
            }
        } else if let Some(state) = self.model.as_mut() {
            state.search(&mut self.modal_list, chars);
        } else if let Some(state) = self.agents.as_mut() {
            state.push_query_chars(chars);
        }
    }

    pub fn move_selection(&mut self, delta: i32, ctx: OverlayCtx<'_>) {
        if let Some(state) = self.resume.as_mut() {
            resume::move_selection_by(state, delta, ctx, &mut self.modal_list);
        } else if let Some(state) = self.help.as_mut() {
            help::move_help_selection(state, delta, ctx, &mut self.modal_list);
        } else if let Some(snapshot) = self.settings.clone() {
            settings::move_selection(&snapshot, delta, ctx, &mut self.modal_list);
        } else if let Some(state) = self.mcps.as_ref() {
            if !state.servers.is_empty() {
                mcps::move_selection_by(state, delta, ctx, &mut self.modal_list);
            } else if !state.read_only {
                state.setup.move_by(&mut self.modal_list, delta);
            }
        } else if let Some(state) = self.skills.as_ref() {
            if !state.items.is_empty() {
                skills::move_selection_by(state, delta, ctx, &mut self.modal_list);
            } else if !state.read_only {
                state.setup.move_by(&mut self.modal_list, delta);
            }
        } else if let Some(state) = self.copy.as_mut() {
            copy::move_selection(state, delta);
        } else if let Some(state) = self.detail_list.as_mut() {
            detail_list::move_selection(state, delta);
        } else if let Some(state) = self.subagents.as_mut() {
            subagents::move_selection(state, delta, ctx);
        } else if let Some(state) = self.agents.as_mut() {
            state.move_by(delta);
        } else if let Some(state) = self.model.as_mut() {
            state.move_by(&mut self.modal_list, delta);
        } else if let Some(state) = self.effort.as_mut() {
            effort::move_selection(state, delta);
        } else if let Some(state) = self.permissions.as_mut() {
            permissions::move_selection(state, delta);
        } else if let Some(state) = self.fork.as_mut() {
            fork::move_selection(state, delta);
        } else if let Some(state) = self.tasks.as_mut() {
            tasks::move_selection(state, delta, ctx);
        } else if let Some(state) = self.queue.as_mut() {
            queue::move_selection(state, delta, ctx.queued.len());
        }
    }

    /// Resume tracks the reading position by expanded session in `sync_selected_id`.
    pub fn reset_detail_scroll_on_input(&mut self) {
        if self.resume.is_none() {
            self.modal_list.detail_scroll = 0;
        }
    }

    pub fn scroll_details(
        &mut self,
        theme: ThemePreference,
        delta: i32,
        ctx: OverlayCtx<'_>,
    ) -> bool {
        if let Some(scroll) = self.modal_chrome.error_scroll.as_mut() {
            scroll.scroll(delta);
            return true;
        }
        if let Some(state) = self.resume.as_mut() {
            resume::scroll_details(theme, state, &mut self.modal_list, delta, ctx)
        } else if let Some(state) = self.mcps.as_ref() {
            mcps::scroll_details(state, &mut self.modal_list, delta, ctx)
        } else if let Some(state) = self.help.as_ref() {
            help::scroll_details(state, &mut self.modal_list, delta, ctx)
        } else if let Some(snapshot) = self.settings.clone() {
            settings::scroll_details(&snapshot, &mut self.modal_list, delta, ctx)
        } else if let Some(state) = self.skills.as_ref() {
            skills::scroll_details(state, &mut self.modal_list, delta, ctx)
        } else {
            false
        }
    }

    pub fn disarm_resume_delete(&mut self) {
        if let Some(state) = self.resume.as_mut() {
            resume::disarm_delete(state);
        }
    }

    pub fn switch_resume_page(&mut self, next: crate::ui::ResumePage) {
        if let Some(state) = self.resume.as_mut() {
            resume::switch_page(state, next, &mut self.modal_list);
        }
    }

    pub fn sync_resume_selected_id(&mut self) {
        if let Some(state) = self.resume.as_mut() {
            resume::sync_selected_id(state, &mut self.modal_list);
        }
    }

    pub fn details_view_rows(&self, width: u16, height: u16) -> usize {
        let search = self.modal_list.search_active;
        if let Some(state) = self.resume.as_ref() {
            resume::list_view_rows(width, height, state, search)
        } else if self.help.is_some() {
            help::list_view_rows(width, height, search)
        } else if self.settings.is_some() {
            settings::list_view_rows(width, height, search)
        } else if let Some(state) = self.skills.as_ref() {
            skills::list_view_rows(width, height, search, state.read_only)
        } else {
            let read_only = self.mcps.as_ref().is_some_and(|state| state.read_only);
            mcps::list_view_rows(width, height, search, read_only)
        }
    }

    pub fn layout(&self) -> OverlayLayout {
        OverlayLayout {
            prompt_history_rows: self
                .prompt_history
                .as_ref()
                .map(prompt_history::PromptHistory::body_row_count)
                .unwrap_or(0),
            copy_rows: self
                .copy
                .as_ref()
                .map(|overlay| overlay.items.len())
                .unwrap_or(0),
            effort_rows: self
                .effort
                .as_ref()
                .map(|overlay| overlay.levels.len())
                .unwrap_or(0),
            permissions_rows: self
                .permissions
                .as_ref()
                .map(|_| permissions::PERMISSION_CHOICES.len())
                .unwrap_or(0),
            fork_rows: self.fork.as_ref().map(|_| fork::BODY_ROWS).unwrap_or(0),
            rename_rows: self.rename.as_ref().map(|_| 1).unwrap_or(0),
            rewind_rows: self
                .rewind
                .as_ref()
                .map(|s| {
                    s.row_count()
                        + usize::from(
                            self.rewind_warning().is_some()
                                && matches!(s, RewindState::Confirm { .. }),
                        )
                })
                .unwrap_or(0),
            session_confirm_rows: self.session_confirm.as_ref().map(|_| 2).unwrap_or(0),
        }
    }

    pub fn dismiss_peers(&mut self, keep: OverlayKind) {
        self.prompt_history = None;
        if keep != OverlayKind::Help {
            self.help = None;
        }
        if keep != OverlayKind::Mcps {
            self.mcps = None;
        }
        if keep != OverlayKind::Skills {
            self.skills = None;
        }
        if keep != OverlayKind::Resume {
            self.resume = None;
        }
        if keep != OverlayKind::Settings {
            self.settings = None;
        }
        if keep != OverlayKind::Tasks {
            self.tasks = None;
        }
        if keep != OverlayKind::Changes {
            self.changes = None;
        }
        self.copy = None;
        self.detail_list = None;
        self.subagents = None;
        self.agents = None;
        self.model = None;
        self.effort = None;
        self.permissions = None;
        self.fork = None;
        self.rename = None;
        if keep == OverlayKind::Queue {
            self.queue_yielded = false;
        } else if self.queue.is_some() {
            self.suspend_queue();
        }
        self.modal_list = ModalListState::new();
        self.modal_chrome = ModalWindowState::new();
    }
}

pub(crate) fn overlay_blocks_modified_char(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char(_))
        && key.modifiers.intersects(
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
        )
}

pub(super) fn is_ctrl_r(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('r' | 'R'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META)
}

pub(super) fn is_ctrl_x(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('x' | 'X'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META)
}

pub(crate) fn paint_modal_header(
    theme: ThemePreference,
    label: &str,
    collapsed: bool,
    selected: bool,
    width: usize,
    query: &str,
) -> Line<'static> {
    modal_list_row_line_with(
        theme,
        (label, ""),
        width,
        selected,
        ModalListRowKind::Header { collapsed },
        ModalListRowStyle::default(),
        query,
    )
}

pub(crate) fn paint_modal_leaf(
    theme: ThemePreference,
    (label, right): (&str, &str),
    selected: bool,
    width: usize,
    collapsed: Option<bool>,
    style: ModalListRowStyle,
    query: &str,
) -> Line<'static> {
    modal_list_row_line_with(
        theme,
        (label, right),
        width,
        selected,
        ModalListRowKind::Leaf { collapsed },
        style,
        query,
    )
}

pub(crate) fn modal_hit(
    index: usize,
    rect: Rect,
    row: &VisibleRow,
) -> (usize, Rect, Option<String>) {
    (
        index,
        rect,
        match row {
            VisibleRow::Header { group_id, .. } => Some(group_id.clone()),
            VisibleRow::Leaf { .. } => None,
        },
    )
}
