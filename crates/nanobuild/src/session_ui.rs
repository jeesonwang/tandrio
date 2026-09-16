use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use unicode_segmentation::UnicodeSegmentation;

use agent::AgentDefinition;
use futures::StreamExt;
use mcp::{McpServerInfo, McpServerStatus};
use protocol::{ConversationItem, SessionMetaItem};
use sampler::SamplerConfig;
use shell::{
    AgentHost, HostError, RewindReport, SessionCommand, SessionEvent, SessionEventReceiver,
    SessionHandle, SessionWiring,
};
use skills::{SkillDiagnostic, SkillInfo};
use tokio::sync::{mpsc, oneshot};
use tools::PermissionDecision;

use crate::config::{
    load_model_catalog, write_skills_disabled, ModelCatalogEntry, ModelCatalogLoad,
};
use crate::extensions_ui::{
    classify_skill_source, format_mcp_status, format_skills_status, mcp_tools_by_server,
    SkillModalGroup,
};
use crate::input::{parse_input, split_continuation, ParsedInput, SlashCommand, SKILL_GONE};
use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::tui::{
    fmt_tokens, git_branch, permission_label, shorten_cwd, skill_slash_entries, slash_commands,
    NullView, SessionView, SystemKind, TuiView,
};

pub use shell::{QueuedKind, QueuedPromptView};

pub(crate) trait TerminalEvents {
    fn handle_terminal(&mut self, event: crossterm::event::Event) -> Option<InputEvent> {
        let _ = event;
        None
    }
}

impl TerminalEvents for NullView {}

impl TerminalEvents for TuiView {
    fn handle_terminal(&mut self, event: crossterm::event::Event) -> Option<InputEvent> {
        let out = self.handle_crossterm(event);
        self.draw_if_dirty();
        out
    }
}

pub enum InputEvent {
    Line(String),
    ResumeSession(PathBuf),
    DeleteListedSession(PathBuf),
    RewindConfirm { target: u64 },
    RewindCancel,
    DeleteConfirm,
    DeleteCancel,
    McpsReconnect { server: String },
    SkillsReload,
    SkillsToggle { name: String },
    QueueRemove(String),
    QueueReorder { prompt_id: String, delta: i32 },
    QueueTake(String),
    QueueSendNow(String),
    CtrlC,
    Eof,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPickerEntry {
    pub path: PathBuf,
    pub title: String,
    pub detail: String,
    pub modified: SystemTime,
    pub id: Option<String>,
    pub created_at: Option<SystemTime>,
    pub git_branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindPick {
    pub prompt_index: u64,
    pub preview: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RewindOverlay {
    Picker {
        points: Vec<RewindPick>,
        selected: usize,
    },
    Confirm {
        target: u64,
        preview: String,
        selected: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteOverlay {
    Confirm { selected: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpOverlay {
    pub session_id: String,
    pub selected: usize,
}

impl DeleteOverlay {
    pub fn confirm() -> Self {
        Self::Confirm { selected: 0 }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpsOverlayRow {
    pub name: String,
    pub status: McpServerStatus,
    pub tool_count: usize,
    pub last_error: Option<String>,
    pub tools: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpsOverlay {
    pub servers: Vec<McpsOverlayRow>,
    pub selected: usize,
    pub expanded: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillsOverlayItem {
    Skill {
        skill: SkillInfo,
        group: SkillModalGroup,
    },
    Diagnostic(SkillDiagnostic),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillsOverlay {
    pub items: Vec<SkillsOverlayItem>,
    pub selected: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyOverlay {
    pub selected: usize,
    pub items: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusOverlay {
    pub selected: usize,
    pub lines: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOverlay {
    pub selected: usize,
    pub current: String,
    pub entries: Vec<ModelCatalogEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameOverlay {
    pub buffer: String,
    pub cursor: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuePane {
    pub selected: usize,
}

impl RenameOverlay {
    pub(crate) fn clamp_cursor(&mut self) {
        if self.cursor > self.buffer.len() {
            self.cursor = self.buffer.len();
        }
        if self.cursor < self.buffer.len() {
            self.cursor = self
                .buffer
                .grapheme_indices(true)
                .map(|(i, _)| i)
                .take_while(|i| *i <= self.cursor)
                .last()
                .unwrap_or(0);
        }
    }

    pub(crate) fn insert_str(&mut self, s: &str) {
        let filtered: String = s
            .chars()
            .filter(|c| *c == '\t' || !c.is_control())
            .collect();
        if filtered.is_empty() {
            return;
        }
        self.clamp_cursor();
        self.buffer.insert_str(self.cursor, &filtered);
        self.cursor += filtered.len();
    }

    pub(crate) fn insert_char(&mut self, c: char) {
        if c.is_control() && c != '\t' {
            return;
        }
        self.clamp_cursor();
        self.buffer.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    pub(crate) fn backspace(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let prev = self.buffer[..self.cursor]
            .graphemes(true)
            .next_back()
            .map(str::len)
            .unwrap_or(0);
        let start = self.cursor - prev;
        self.buffer.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    pub(crate) fn delete(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.buffer.len() {
            return;
        }
        let next = self.buffer[self.cursor..]
            .graphemes(true)
            .next()
            .map(str::len)
            .unwrap_or(0);
        self.buffer
            .replace_range(self.cursor..self.cursor + next, "");
    }

    pub(crate) fn move_left(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let prev = self.buffer[..self.cursor]
            .graphemes(true)
            .next_back()
            .map(str::len)
            .unwrap_or(0);
        self.cursor -= prev;
    }

    pub(crate) fn move_right(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.buffer.len() {
            return;
        }
        let next = self.buffer[self.cursor..]
            .graphemes(true)
            .next()
            .map(str::len)
            .unwrap_or(0);
        self.cursor += next;
    }

    pub(crate) fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub(crate) fn move_end(&mut self) {
        self.cursor = self.buffer.len();
    }
}

pub(crate) fn rename_overlay_from(path: &Path, items: &[ConversationItem]) -> RenameOverlay {
    let buffer = chat::session_picker_title(path)
        .or_else(|| first_user_title_from_items(items))
        .unwrap_or_default();
    let cursor = buffer.len();
    RenameOverlay { buffer, cursor }
}

fn first_user_title_from_items(items: &[ConversationItem]) -> Option<String> {
    items.iter().find_map(|item| {
        if item.is_environment_context() {
            return None;
        }
        let ConversationItem::User(user) = item else {
            return None;
        };
        let normalized = user
            .content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !normalized.is_empty() {
            Some(
                normalized
                    .chars()
                    .take(chat::SESSION_PREVIEW_TITLE_CHARS)
                    .collect(),
            )
        } else if !user.images.is_empty() {
            Some("Untitled session".into())
        } else {
            None
        }
    })
}

pub(crate) fn model_overlay_from(catalog: &ModelCatalogLoad, current: &str) -> ModelOverlay {
    let selected = catalog
        .entries
        .iter()
        .position(|entry| entry.id == current)
        .unwrap_or(0);
    ModelOverlay {
        selected,
        current: current.to_string(),
        entries: catalog.entries.clone(),
    }
}

struct StatusSnapshot {
    model: String,
    used_tokens: Option<u64>,
    context_window: u64,
    auto_compact_threshold_percent: u8,
    base_url: String,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn status_overlay_from(
    model: &str,
    bypass: bool,
    accept_edits: bool,
    used_tokens: Option<u64>,
    context_window: u64,
    auto_compact_threshold_percent: u8,
    session_id: &str,
    cwd: &Path,
    home: Option<&Path>,
    base_url: &str,
) -> StatusOverlay {
    let used = used_tokens
        .map(fmt_tokens)
        .unwrap_or_else(|| "—".to_string());
    StatusOverlay {
        selected: 0,
        lines: vec![
            ("model".into(), model.to_string()),
            (
                "permission".into(),
                permission_label(bypass, accept_edits).to_string(),
            ),
            (
                "tokens".into(),
                format!(
                    "{used} / {} (compact {auto_compact_threshold_percent}%)",
                    fmt_tokens(context_window)
                ),
            ),
            ("session".into(), session_id.to_string()),
            ("cwd".into(), shorten_cwd(cwd, home)),
            ("endpoint".into(), status_endpoint(base_url)),
        ],
    }
}

fn status_endpoint(base_url: &str) -> String {
    match url::Url::parse(base_url) {
        Ok(parsed) => parsed
            .host_str()
            .map(str::to_string)
            .unwrap_or_else(|| strip_url_userinfo(base_url)),
        Err(_) => strip_url_userinfo(base_url),
    }
}

fn strip_url_userinfo(raw: &str) -> String {
    let Some(scheme_end) = raw.find("://") else {
        return raw.to_string();
    };
    let rest_start = scheme_end + 3;
    let rest = &raw[rest_start..];
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..host_end];
    match authority.rfind('@') {
        Some(at) => format!(
            "{}{}{}",
            &raw[..rest_start],
            &authority[at + 1..],
            &rest[host_end..]
        ),
        None => raw.to_string(),
    }
}

pub(crate) fn copy_overlay_from_items(items: &[ConversationItem]) -> Option<CopyOverlay> {
    let items: Vec<String> = items
        .iter()
        .rev()
        .filter_map(|item| match item {
            ConversationItem::Assistant(assistant) if !assistant.content.trim().is_empty() => {
                Some(assistant.content.clone())
            }
            _ => None,
        })
        .collect();
    if items.is_empty() {
        None
    } else {
        Some(CopyOverlay { selected: 0, items })
    }
}

#[derive(Default)]
struct McpsSkillsUi {
    mcps: Option<McpsOverlay>,
    skills: Option<SkillsOverlay>,
    mcps_open: bool,
    skills_open: bool,
}

impl McpsSkillsUi {
    fn close(&mut self, view: &mut dyn SessionView) {
        self.mcps = None;
        self.skills = None;
        self.mcps_open = false;
        self.skills_open = false;
        let _ = view.set_mcps_overlay(None);
        let _ = view.set_skills_overlay(None);
    }

    fn sync_from_view(&mut self, view: &dyn SessionView) {
        // Esc closes the overlay in the view with no InputEvent.
        self.mcps_open = view.mcps_overlay_is_open();
        self.skills_open = view.skills_overlay_is_open();
        if !self.mcps_open {
            self.mcps = None;
        }
        if !self.skills_open {
            self.skills = None;
        }
    }
}

impl RewindOverlay {
    pub fn picker(points: Vec<RewindPick>) -> Option<Self> {
        if points.is_empty() {
            return None;
        }
        let selected = points.len() - 1;
        Some(Self::Picker { points, selected })
    }

    pub fn confirm(target: u64, preview: impl Into<String>) -> Self {
        Self::Confirm {
            target,
            preview: preview.into(),
            selected: 0,
        }
    }
}

const REWIND_PREVIEW_MAX_CHARS: usize = 60;

pub fn rewind_preview(content: &str) -> String {
    let first = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first.is_empty() {
        return "(no preview)".into();
    }
    if first.chars().count() > REWIND_PREVIEW_MAX_CHARS {
        let truncated: String = first
            .chars()
            .take(REWIND_PREVIEW_MAX_CHARS.saturating_sub(1))
            .collect();
        format!("{truncated}\u{2026}")
    } else {
        first.to_string()
    }
}

pub fn rewind_picks_from_items(items: &[ConversationItem]) -> Vec<RewindPick> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(user) if item.is_environment_context() => None,
            ConversationItem::User(user) => Some(RewindPick {
                prompt_index: user.prompt_index?,
                preview: rewind_preview(&user.content),
            }),
            ConversationItem::SessionMeta(_) => None,
            _ => None,
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptQueueView {
    pub running_prompt_id: Option<String>,
    pub queued: Vec<QueuedPromptView>,
}

impl PromptQueueView {
    pub fn apply(&mut self, event: &SessionEvent) {
        if let SessionEvent::PromptQueueState {
            running_prompt_id,
            queued,
        } = event
        {
            self.running_prompt_id = running_prompt_id.clone();
            self.queued = queued.clone();
        }
    }

    pub fn queued_count(&self) -> usize {
        self.queued.len()
    }

    pub fn busy(&self) -> bool {
        self.running_prompt_id.is_some() || self.queued_count() > 0
    }

    pub fn mark_submitted(&mut self, prompt_id: String) {
        if !self.busy() {
            self.running_prompt_id = Some(prompt_id);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiOperation {
    LoadingSession,
    ClearingSession,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionReplaceRequest {
    operation: UiOperation,
    resume_path: Option<PathBuf>,
    abandon_path: Option<PathBuf>,
}

enum SessionReplacePhase {
    WaitingForOperation(SessionReplaceRequest),
    Cancelling(SessionReplaceRequest),
    Creating {
        request: SessionReplaceRequest,
        future: SessionCreateFuture,
    },
}

pub(crate) type SessionCreateFuture =
    Pin<Box<dyn Future<Output = Result<PreparedSession, String>> + Send>>;
pub(crate) type SessionFactory = Arc<dyn Fn(Option<PathBuf>) -> SessionCreateFuture + Send + Sync>;

pub(crate) struct UninstalledHandleGuard {
    handle: Option<SessionHandle>,
}

impl UninstalledHandleGuard {
    pub(crate) fn capture(handle: SessionHandle) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    pub(crate) fn take(&mut self) -> Option<SessionHandle> {
        self.handle.take()
    }
}

impl Drop for UninstalledHandleGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.send(SessionCommand::Shutdown);
        }
    }
}

pub(crate) struct PreparedSession {
    pub(crate) guard: UninstalledHandleGuard,
    pub(crate) events: SessionEventReceiver,
    pub(crate) items: Vec<ConversationItem>,
}

impl PreparedSession {
    pub(crate) async fn from_handle(handle: SessionHandle) -> Result<Self, String> {
        let guard = UninstalledHandleGuard::capture(handle);
        let events = guard
            .handle
            .as_ref()
            .ok_or_else(|| "replacement handle missing".to_string())?
            .subscribe()
            .map_err(|err| format!("{err:?}"))?;
        let items = guard
            .handle
            .as_ref()
            .ok_or_else(|| "replacement handle missing".to_string())?
            .items()
            .await?;
        Ok(Self {
            guard,
            events,
            items,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReplaceBusy {
    queue: bool,
    compact: bool,
    rewind: bool,
}

impl ReplaceBusy {
    fn from_state(
        queue: &PromptQueueView,
        compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
        rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    ) -> Self {
        Self {
            queue: queue.busy(),
            compact: compact_rx.is_some(),
            rewind: rewind_rx.is_some(),
        }
    }
}

fn start_session_replace(
    request: SessionReplaceRequest,
    busy: ReplaceBusy,
    factory: &SessionFactory,
) -> SessionReplacePhase {
    if busy.rewind {
        SessionReplacePhase::WaitingForOperation(request)
    } else if busy.queue || busy.compact {
        SessionReplacePhase::Cancelling(request)
    } else {
        enter_creating(request, factory)
    }
}

fn enter_creating(request: SessionReplaceRequest, factory: &SessionFactory) -> SessionReplacePhase {
    let future = factory(request.resume_path.clone());
    SessionReplacePhase::Creating { request, future }
}

fn advance_cancelling_to_creating(
    phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
) -> bool {
    match phase.take() {
        Some(SessionReplacePhase::Cancelling(request)) => {
            *phase = Some(enter_creating(request, factory));
            true
        }
        other => {
            *phase = other;
            false
        }
    }
}

fn advance_waiting_to_creating(
    phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
) -> bool {
    match phase.take() {
        Some(SessionReplacePhase::WaitingForOperation(request)) => {
            *phase = Some(enter_creating(request, factory));
            true
        }
        other => {
            *phase = other;
            false
        }
    }
}

fn apply_replace_phase_to_view(phase: &SessionReplacePhase, view: &mut dyn SessionView) {
    view.set_session_replace_pending(true);
    match phase {
        SessionReplacePhase::Creating { request, .. } => {
            view.set_ui_operation(Some(request.operation));
        }
        SessionReplacePhase::Cancelling(_) => view.set_cancelling(),
        SessionReplacePhase::WaitingForOperation(_) => {}
    }
}

fn clear_replace_ui(view: &mut dyn SessionView) {
    view.set_ui_operation(None);
    view.set_session_replace_pending(false);
}

fn cancellable_busy(
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
) -> bool {
    queue.busy() || compact_rx.is_some()
}

fn delete_pending(
    delete_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    after_cancel: &AfterCancel,
) -> bool {
    delete_rx.is_some() || matches!(after_cancel, AfterCancel::Delete)
}

fn dismiss_delete_overlay(open: &mut bool, view: &mut dyn SessionView) {
    *open = false;
    view.set_delete_overlay(None);
}

fn maybe_enter_creating_from_cancel(
    phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
    view: &mut dyn SessionView,
) -> bool {
    if advance_cancelling_to_creating(phase, factory) {
        if let Some(phase) = phase.as_ref() {
            apply_replace_phase_to_view(phase, view);
        }
        true
    } else {
        false
    }
}

fn maybe_enter_creating_from_waiting(
    phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
    view: &mut dyn SessionView,
) -> bool {
    if advance_waiting_to_creating(phase, factory) {
        if let Some(phase) = phase.as_ref() {
            apply_replace_phase_to_view(phase, view);
        }
        true
    } else {
        false
    }
}

fn finish_session_loop(
    view: &mut dyn SessionView,
    replace_phase: Option<SessionReplacePhase>,
    code: i32,
) -> i32 {
    drop(replace_phase);
    clear_replace_ui(view);
    code
}

#[allow(clippy::too_many_arguments)]
fn request_session_replace(
    request: SessionReplaceRequest,
    handle: &SessionHandle,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    cancel_ack: &mut Option<oneshot::Receiver<()>>,
    replace_phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
    overlays: &mut McpsSkillsUi,
    view: &mut dyn SessionView,
) {
    overlays.close(view);
    let busy = ReplaceBusy::from_state(queue, compact_rx, rewind_rx);
    if (busy.queue || busy.compact) && !busy.rewind {
        request_cancel(handle, cancel_ack);
    }
    let phase = start_session_replace(request, busy, factory);
    apply_replace_phase_to_view(&phase, view);
    *replace_phase = Some(phase);
}

#[allow(clippy::too_many_arguments)]
fn install_prepared_session(
    handle: &mut SessionHandle,
    events: &mut SessionEventReceiver,
    asks_rx: &mut mpsc::UnboundedReceiver<PermissionAsk>,
    queue: &mut PromptQueueView,
    active_ask: &mut Option<PermissionAsk>,
    cancel_ack: &mut Option<oneshot::Receiver<()>>,
    compact_rx: &mut Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &mut Option<oneshot::Receiver<RewindReport>>,
    mcp_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    mcp_cache: &mut Vec<McpServerInfo>,
    skills_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skill_toggle_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skills_cache: &mut Vec<SkillInfo>,
    overlays: &mut McpsSkillsUi,
    delete_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    pending_line: &mut Option<String>,
    pending_rewind: &mut Option<PendingRewind>,
    after_cancel: &mut AfterCancel,
    view: &mut dyn SessionView,
    mut prepared: PreparedSession,
    branch: Option<&str>,
) {
    let Some(new_handle) = prepared.guard.take() else {
        view.system("replacement handle missing", SystemKind::Error);
        clear_replace_ui(view);
        return;
    };
    handle.send(SessionCommand::Shutdown);
    *handle = new_handle;
    *events = prepared.events;
    *queue = PromptQueueView::default();
    *active_ask = None;
    *cancel_ack = None;
    *compact_rx = None;
    *rewind_rx = None;
    *mcp_rx = None;
    *mcp_cache = handle.mcp_status();
    *skills_rx = None;
    *skill_toggle_rx = None;
    *skills_cache = handle.skills_status();
    overlays.close(view);
    *delete_rx = None;
    *pending_line = None;
    *pending_rewind = None;
    *after_cancel = AfterCancel::None;
    while asks_rx.try_recv().is_ok() {}
    apply_replaced_session_to_view(view, queue, &prepared.items);
    view.set_header(branch, &handle.cwd());
    view.set_skill_slash_entries(&skill_slash_entries(skills_cache));
}

fn host_session_factory(
    cwd: PathBuf,
    definition: AgentDefinition,
    sampler: SamplerConfig,
    permission: Arc<InteractivePermission>,
    max_turns: Option<u32>,
    wiring: SessionWiring,
) -> SessionFactory {
    Arc::new(move |resume_path| {
        let cwd = cwd.clone();
        let definition = definition.clone();
        let sampler = sampler.clone();
        let permission = permission.clone();
        let wiring = wiring.clone();
        Box::pin(async move {
            let handle = AgentHost::new_session_with_max_turns(
                cwd,
                definition,
                sampler,
                permission,
                resume_path,
                max_turns,
                wiring,
            )
            .await
            .map_err(|err| err.to_string())?;
            PreparedSession::from_handle(handle).await
        })
    })
}

/// `apply` ignores `TurnEnded`, so `running_prompt_id` is still the turn that just ended.
fn should_begin_turn_after_ended(queue: &PromptQueueView) -> bool {
    queue.queued_count() > 0
}

fn session_busy(
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
) -> bool {
    queue.busy() || compact_rx.is_some() || rewind_rx.is_some()
}

fn reject_compact_message(compact_running: bool) -> &'static str {
    if compact_running {
        "compact is already running"
    } else {
        "a turn or queued prompt is already pending"
    }
}

fn reject_rewind_message(rewind_running: bool) -> &'static str {
    if rewind_running {
        "rewind is already running"
    } else {
        "a turn or queued prompt is already pending"
    }
}

#[derive(Clone, Copy)]
struct PendingRewind {
    target: u64,
}

pub struct SessionUiOptions {
    pub resume_path: Option<PathBuf>,
    pub first_prompt: Option<String>,
    pub max_turns: Option<u32>,
    pub wiring: SessionWiring,
    pub config_path: Option<PathBuf>,
}

#[allow(clippy::too_many_arguments)]
pub async fn run_session_ui(
    cwd: PathBuf,
    definition: AgentDefinition,
    sampler: SamplerConfig,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    resume_path: Option<PathBuf>,
    first_prompt: Option<String>,
    wiring: SessionWiring,
) -> i32 {
    run_session_ui_with_options(
        cwd,
        definition,
        sampler,
        permission,
        asks_rx,
        SessionUiOptions {
            resume_path,
            first_prompt,
            max_turns: None,
            wiring,
            config_path: None,
        },
    )
    .await
}

pub async fn run_session_ui_with_options(
    cwd: PathBuf,
    definition: AgentDefinition,
    sampler: SamplerConfig,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    options: SessionUiOptions,
) -> i32 {
    run_session_ui_with_input_options(cwd, definition, sampler, permission, asks_rx, options, None)
        .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_session_ui_with_input(
    cwd: PathBuf,
    definition: AgentDefinition,
    sampler: SamplerConfig,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    resume_path: Option<PathBuf>,
    first_prompt: Option<String>,
    input_rx: Option<mpsc::UnboundedReceiver<InputEvent>>,
    wiring: SessionWiring,
) -> i32 {
    run_session_ui_with_input_options(
        cwd,
        definition,
        sampler,
        permission,
        asks_rx,
        SessionUiOptions {
            resume_path,
            first_prompt,
            max_turns: None,
            wiring,
            config_path: None,
        },
        input_rx,
    )
    .await
}

pub async fn run_session_ui_with_input_options(
    cwd: PathBuf,
    definition: AgentDefinition,
    sampler: SamplerConfig,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    options: SessionUiOptions,
    input_rx: Option<mpsc::UnboundedReceiver<InputEvent>>,
) -> i32 {
    let SessionUiOptions {
        resume_path,
        first_prompt,
        max_turns,
        wiring,
        config_path,
    } = options;
    let handle = match AgentHost::new_session_with_max_turns(
        cwd,
        definition.clone(),
        sampler.clone(),
        permission.clone(),
        resume_path,
        max_turns,
        wiring.clone(),
    )
    .await
    {
        Ok(handle) => handle,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let events = match handle.subscribe() {
        Ok(events) => events,
        Err(err) => {
            eprintln!("{err:?}");
            return 2;
        }
    };
    let items = handle.items().await.unwrap_or_default();
    // spec §9: GetItems → git branch (500ms) → then alt-screen.
    let branch = git_branch(&handle.cwd());
    let factory = host_session_factory(
        handle.cwd(),
        definition.clone(),
        sampler.clone(),
        permission.clone(),
        max_turns,
        wiring.clone(),
    );
    if let Some(input_rx) = input_rx {
        let mut view = NullView::default();
        view.replace_items(&items);
        view.reset_usage();
        run_session_loop_with_max_turns(
            handle,
            events,
            permission,
            asks_rx,
            Some(input_rx),
            None,
            first_prompt,
            sampler,
            branch,
            factory,
            config_path,
            wiring.skill_user_dir,
            wiring.skill_home,
            &mut view,
        )
        .await
    } else {
        let cwd = handle.cwd();
        let mut view = match TuiView::enter() {
            Ok(view) => view,
            Err(err) => {
                eprintln!("{err}");
                return 2;
            }
        };
        view.set_header(branch.as_deref(), &cwd);
        view.replace_items(&items);
        view.reset_usage();
        let term_rx = spawn_crossterm_events();
        run_session_loop_with_max_turns(
            handle,
            events,
            permission,
            asks_rx,
            None,
            Some(term_rx),
            first_prompt,
            sampler,
            branch,
            factory,
            config_path,
            wiring.skill_user_dir,
            wiring.skill_home,
            &mut view,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_session_loop(
    handle: SessionHandle,
    events: SessionEventReceiver,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    input_rx: mpsc::UnboundedReceiver<InputEvent>,
    first_prompt: Option<String>,
    definition: AgentDefinition,
    sampler: SamplerConfig,
    wiring: SessionWiring,
) -> i32 {
    let factory = host_session_factory(
        handle.cwd(),
        definition.clone(),
        sampler.clone(),
        permission.clone(),
        None,
        wiring.clone(),
    );
    let mut view = NullView::default();
    run_session_loop_with_factory(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        None,
        first_prompt,
        definition,
        sampler,
        wiring,
        factory,
        &mut view,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_session_loop_with_factory<V: SessionView + TerminalEvents>(
    handle: SessionHandle,
    events: SessionEventReceiver,
    permission: Arc<InteractivePermission>,
    asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    input_rx: mpsc::UnboundedReceiver<InputEvent>,
    term_rx: Option<mpsc::UnboundedReceiver<crossterm::event::Event>>,
    first_prompt: Option<String>,
    _definition: AgentDefinition,
    sampler: SamplerConfig,
    wiring: SessionWiring,
    factory: SessionFactory,
    view: &mut V,
) -> i32 {
    let branch = git_branch(&handle.cwd());
    run_session_loop_with_max_turns(
        handle,
        events,
        permission,
        asks_rx,
        Some(input_rx),
        term_rx,
        first_prompt,
        sampler,
        branch,
        factory,
        None,
        wiring.skill_user_dir,
        wiring.skill_home,
        view,
    )
    .await
}

fn spawn_crossterm_events() -> mpsc::UnboundedReceiver<crossterm::event::Event> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut stream = crossterm::event::EventStream::new();
        while let Some(item) = stream.next().await {
            match item {
                Ok(ev) => {
                    if tx.send(ev).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    rx
}

#[allow(clippy::too_many_arguments)]
async fn run_session_loop_with_max_turns<V: SessionView + TerminalEvents>(
    mut handle: SessionHandle,
    mut events: SessionEventReceiver,
    permission: Arc<InteractivePermission>,
    mut asks_rx: mpsc::UnboundedReceiver<PermissionAsk>,
    mut input_rx: Option<mpsc::UnboundedReceiver<InputEvent>>,
    mut term_rx: Option<mpsc::UnboundedReceiver<crossterm::event::Event>>,
    first_prompt: Option<String>,
    sampler: SamplerConfig,
    branch: Option<String>,
    factory: SessionFactory,
    config_path: Option<PathBuf>,
    skill_user_dir: Option<PathBuf>,
    skill_home: Option<PathBuf>,
    view: &mut V,
) -> i32 {
    let mut queue = PromptQueueView::default();
    let mut active_ask: Option<PermissionAsk> = None;
    let mut cancel_ack: Option<oneshot::Receiver<()>> = None;
    let mut compact_rx: Option<oneshot::Receiver<Result<bool, String>>> = None;
    let mut rewind_rx: Option<oneshot::Receiver<RewindReport>> = None;
    let mut mcp_rx: Option<oneshot::Receiver<Result<(), String>>> = None;
    let mut mcp_cache = handle.mcp_status();
    let mut skills_rx: Option<oneshot::Receiver<Result<(), String>>> = None;
    let mut skill_toggle_rx: Option<oneshot::Receiver<Result<(), String>>> = None;
    let mut skills_cache = handle.skills_status();
    let mut overlays = McpsSkillsUi::default();
    let mut delete_rx: Option<oneshot::Receiver<Result<(), String>>> = None;
    let mut delete_overlay_open = false;
    let mut pending_rewind: Option<PendingRewind> = None;
    let mut after_cancel = AfterCancel::None;
    let mut pending_line: Option<String> = None;
    let mut replace_phase: Option<SessionReplacePhase> = None;
    // TUI views coalesce dirty state on their frame clock; idle frames do not redraw.
    let mut ticks = tokio::time::interval(view.frame_interval());
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    view.set_model(&sampler.model);
    view.set_header(branch.as_deref(), &handle.cwd());
    view.set_context_window(sampler.context_window);
    view.set_auto_compact_threshold_percent(sampler.auto_compact_threshold_percent);
    view.set_permission_mode(permission.bypass(), permission.accept_edits());
    let mut status_snapshot = StatusSnapshot {
        model: sampler.model.clone(),
        used_tokens: None,
        context_window: sampler.context_window,
        auto_compact_threshold_percent: sampler.auto_compact_threshold_percent,
        base_url: sampler.base_url.clone(),
    };
    let mut model_catalog = match config_path.as_deref() {
        Some(path) => load_model_catalog(path, &sampler.model)
            .unwrap_or_else(|_| current_only_catalog(&sampler.model)),
        None => current_only_catalog(&sampler.model),
    };
    view.set_queue(&queue);
    view.set_skill_slash_entries(&skill_slash_entries(&skills_cache));

    if let Some(text) = first_prompt {
        if !text.is_empty() {
            view.echo_user(&text);
            view.begin_turn();
            let prompt_id = send_prompt(&handle, text);
            queue.mark_submitted(prompt_id);
            view.set_queue(&queue);
        }
    }

    loop {
        tokio::select! {
            biased;
            ask = asks_rx.recv() => if let Some(ask) = ask {
                dismiss_delete_overlay(&mut delete_overlay_open, view);
                let name = ask.display_name();
                if let Some(preview) = &ask.preview {
                    view.set_permission_preview(&name, preview);
                } else {
                    view.set_permission_ask(Some((&name, &ask.summary)));
                }
                active_ask = Some(ask);
            },
            event = events.recv(), if delete_rx.is_none() => match event {
                Some(event) => {
                    view.apply_event(&event);
                    if let SessionEvent::Usage { used_tokens } = &event {
                        status_snapshot.used_tokens = Some(*used_tokens);
                    }
                    if let SessionEvent::McpServersUpdated {
                        epoch,
                        servers,
                        ..
                    } = &event
                    {
                        if *epoch == handle.extension_snapshot().epoch {
                            mcp_cache = servers.clone();
                            if overlays.mcps_open {
                                refresh_mcps_overlay(
                                    view,
                                    &mcp_cache,
                                    &mcp_tools_map(&handle),
                                    &mut overlays,
                                );
                            }
                        }
                    }
                    if matches!(event, SessionEvent::PromptQueueState { .. }) {
                        queue.apply(&event);
                        view.set_queue(&queue);
                    }
                    if let SessionEvent::SkillInvocationUpdated {
                        prompt_id,
                        error: Some(error),
                        ..
                    } = &event
                    {
                        view.system(
                            &format!("skill {prompt_id}: {error}"),
                            SystemKind::Error,
                        );
                    }
                    if let SessionEvent::TurnEnded { .. } = &event {
                        cancel_ack = None;
                        let replacing = matches!(
                            replace_phase,
                            Some(SessionReplacePhase::Cancelling(_))
                        );
                        if !replacing && should_begin_turn_after_ended(&queue) {
                            view.begin_turn();
                        }
                        maybe_enter_creating_from_cancel(
                            &mut replace_phase,
                            &factory,
                            view,
                        );
                        if let Some(code) = apply_after_cancel(
                            &mut after_cancel,
                            &handle,
                            &mut delete_rx,
                        )
                        .await
                        {
                            return finish_session_loop(view, replace_phase, code);
                        }
                    }
                }
                None => {
                    view.system("session actor exited unexpectedly", SystemKind::Error);
                    return finish_session_loop(view, replace_phase, 1);
                }
            },
            _ack = async {
                match cancel_ack.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => None,
                }
            }, if cancel_ack.is_some() => {
                cancel_ack = None;
                maybe_enter_creating_from_cancel(&mut replace_phase, &factory, view);
                if let Some(code) = apply_after_cancel(
                    &mut after_cancel,
                    &handle,
                    &mut delete_rx,
                )
                .await
                {
                    return finish_session_loop(view, replace_phase, code);
                }
            },
            compact = async {
                match compact_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if compact_rx.is_some() => {
                compact_rx = None;
                match compact {
                    Some(Ok(Ok(true))) => {}
                    Some(Ok(Ok(false))) => view.system("nothing to compact", SystemKind::Info),
                    Some(Ok(Err(err))) => view.system(&err, SystemKind::Error),
                    Some(Err(_)) | None => view.system("compact failed", SystemKind::Error),
                }
            },
            mcp = async {
                match mcp_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if mcp_rx.is_some() => {
                mcp_rx = None;
                mcp_cache = handle.mcp_status();
                match mcp {
                    Some(Ok(Ok(()))) => notify_user(
                        view,
                        overlays.mcps_open,
                        "mcp reconnect completed",
                        SystemKind::Info,
                    ),
                    Some(Ok(Err(err))) => notify_user(view, overlays.mcps_open, &err, SystemKind::Error),
                    Some(Err(_)) | None => notify_user(
                        view,
                        overlays.mcps_open,
                        "mcp reconnect failed",
                        SystemKind::Error,
                    ),
                }
                if overlays.mcps_open {
                    refresh_mcps_overlay(
                        view,
                        &mcp_cache,
                        &mcp_tools_map(&handle),
                        &mut overlays,
                    );
                }
            },
            skills = async {
                match skills_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if skills_rx.is_some() => {
                skills_rx = None;
                skills_cache = handle.skills_status();
                view.set_skill_slash_entries(&skill_slash_entries(&skills_cache));
                let result = match skills {
                    Some(Ok(Ok(()))) => Ok(()),
                    Some(Ok(Err(err))) => Err(err),
                    Some(Err(_)) | None => Err("skills reload failed".into()),
                };
                finish_skills_reload(
                    view,
                    &skills_cache,
                    &handle.skills_diagnostics(),
                    &handle.cwd(),
                    dirs::home_dir().as_deref(),
                    skill_user_dir.as_deref(),
                    skill_home.as_deref(),
                    &mut overlays,
                    result,
                );
            },
            skill_toggle = async {
                match skill_toggle_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if skill_toggle_rx.is_some() => {
                skill_toggle_rx = None;
                match skill_toggle {
                    Some(Ok(Ok(()))) => {
                        skills_cache = handle.skills_status();
                        view.set_skill_slash_entries(&skill_slash_entries(&skills_cache));
                        if overlays.skills_open {
                            refresh_skills_overlay(
                                view,
                                &skills_cache,
                                &handle.skills_diagnostics(),
                                skill_user_dir.as_deref(),
                                skill_home.as_deref(),
                                &mut overlays,
                            );
                        }
                    }
                    Some(Ok(Err(err))) if err == "busy" => notify_user(
                        view,
                        overlays.skills_open,
                        "saved to config; press r to apply",
                        SystemKind::Error,
                    ),
                    Some(Ok(Err(err))) => {
                        notify_user(view, overlays.skills_open, &err, SystemKind::Error)
                    }
                    Some(Err(_)) | None => notify_user(
                        view,
                        overlays.skills_open,
                        "skill toggle failed",
                        SystemKind::Error,
                    ),
                }
            },
            deleted = async {
                match delete_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if delete_rx.is_some() => {
                match deleted {
                    Some(Ok(Ok(()))) => return finish_session_loop(view, replace_phase, 0),
                    Some(Ok(Err(err))) => {
                        view.system(&format!("delete failed: {err}"), SystemKind::Error);
                        return finish_session_loop(view, replace_phase, 1);
                    }
                    Some(Err(_)) | None => {
                        view.system("delete failed", SystemKind::Error);
                        return finish_session_loop(view, replace_phase, 1);
                    }
                }
            },
            rewind = async {
                match rewind_rx.as_mut() {
                    Some(rx) => Some(rx.await),
                    None => None,
                }
            }, if rewind_rx.is_some() => {
                rewind_rx = None;
                match rewind {
                    Some(Ok(report)) => {
                        if report.message == "rewound" {
                            overlays.close(view);
                            view.replace_items(&handle.items().await.unwrap_or_default());
                            if let Some(prompt) = report.prompt_text.as_deref() {
                                view.set_input(prompt);
                            }
                        }
                        show_rewind_report(view, &report);
                    }
                    Some(Err(_)) | None => view.system("rewind failed", SystemKind::Error),
                }
                if let Some(code) = apply_after_cancel(
                    &mut after_cancel,
                    &handle,
                    &mut delete_rx,
                )
                .await
                {
                    return finish_session_loop(view, replace_phase, code);
                }
                let _ = maybe_enter_creating_from_waiting(&mut replace_phase, &factory, view);
            },
            prepared = async {
                match replace_phase.as_mut() {
                    Some(SessionReplacePhase::Creating { future, request }) => {
                        let abandon_path = request.abandon_path.clone();
                        Some((future.as_mut().await, abandon_path))
                    }
                    _ => None,
                }
            }, if matches!(replace_phase, Some(SessionReplacePhase::Creating { .. })) => {
                let Some((result, abandon_path)) = prepared else { continue };
                replace_phase = None;
                match result {
                    Ok(prepared) => {
                        if abandon_path
                            .as_ref()
                            .is_some_and(|path| path == &handle.session_path())
                        {
                            let _ = handle.delete().await;
                        }
                        install_prepared_session(
                            &mut handle,
                            &mut events,
                            &mut asks_rx,
                            &mut queue,
                            &mut active_ask,
                            &mut cancel_ack,
                            &mut compact_rx,
                            &mut rewind_rx,
                            &mut mcp_rx,
                            &mut mcp_cache,
                            &mut skills_rx,
                            &mut skill_toggle_rx,
                            &mut skills_cache,
                            &mut overlays,
                            &mut delete_rx,
                            &mut pending_line,
                            &mut pending_rewind,
                            &mut after_cancel,
                            view,
                            prepared,
                            branch.as_deref(),
                        );
                        status_snapshot.used_tokens = None;
                    }
                    Err(err) => {
                        view.system(&err, SystemKind::Error);
                        clear_replace_ui(view);
                    }
                }
            },
            input = async {
                match input_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => None,
                }
            }, if input_rx.is_some() => match input {
                Some(ev) => {
                    if let Some(code) = dispatch_input(
                        ev,
                        &mut handle,
                        &permission,
                        &mut queue,
                        &mut active_ask,
                        &mut cancel_ack,
                        &mut compact_rx,
                        &mut rewind_rx,
                        &mut mcp_rx,
                        &mcp_cache,
                        &mut skills_rx,
                        &mut skill_toggle_rx,
                        &mut skills_cache,
                        &mut overlays,
                        config_path.as_deref(),
                        &mut delete_rx,
                        &mut delete_overlay_open,
                        &mut pending_rewind,
                        &mut after_cancel,
                        &mut pending_line,
                        &mut replace_phase,
                        &factory,
                        &mut status_snapshot,
                        &mut model_catalog,
                        skill_user_dir.as_deref(),
                        skill_home.as_deref(),
                        view,
                    )
                    .await
                    {
                        return finish_session_loop(view, replace_phase, code);
                    }
                }
                None => {
                    input_rx = None;
                    if rewind_rx.is_some() {
                        remember_exit_after_cancel(&mut after_cancel, 0);
                    } else if !delete_pending(&delete_rx, &after_cancel) {
                        handle_exit(&handle, cancellable_busy(&queue, &compact_rx)).await;
                        return finish_session_loop(view, replace_phase, 0);
                    }
                }
            },
            term = async {
                match term_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => None,
                }
            }, if term_rx.is_some() => match term {
                Some(ev) => {
                    if let Some(input) = view.handle_terminal(ev) {
                        if let Some(code) = dispatch_input(
                            input,
                            &mut handle,
                            &permission,
                            &mut queue,
                            &mut active_ask,
                            &mut cancel_ack,
                            &mut compact_rx,
                            &mut rewind_rx,
                            &mut mcp_rx,
                            &mcp_cache,
                            &mut skills_rx,
                            &mut skill_toggle_rx,
                            &mut skills_cache,
                            &mut overlays,
                            config_path.as_deref(),
                            &mut delete_rx,
                            &mut delete_overlay_open,
                            &mut pending_rewind,
                            &mut after_cancel,
                            &mut pending_line,
                            &mut replace_phase,
                            &factory,
                            &mut status_snapshot,
                            &mut model_catalog,
                            skill_user_dir.as_deref(),
                            skill_home.as_deref(),
                            view,
                        )
                        .await
                        {
                            return finish_session_loop(view, replace_phase, code);
                        }
                    }
                }
                None => {
                    term_rx = None;
                    if rewind_rx.is_some() {
                        remember_exit_after_cancel(&mut after_cancel, 0);
                    } else if !delete_pending(&delete_rx, &after_cancel) {
                        handle_exit(&handle, cancellable_busy(&queue, &compact_rx)).await;
                        return finish_session_loop(view, replace_phase, 0);
                    }
                }
            },
            _ = ticks.tick(), if view.needs_frame() => view.tick(Instant::now()),
        }
    }
}

pub async fn handle_clear<F, Fut>(
    handle: &SessionHandle,
    turn_running: bool,
    create_new: F,
) -> Result<(SessionHandle, SessionEventReceiver), String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<SessionHandle, HostError>>,
{
    if turn_running {
        wait_cancel_ack(handle).await;
    }
    let new_handle = create_new().await.map_err(|err| err.to_string())?;
    let mut guard = UninstalledHandleGuard::capture(new_handle);
    let events = guard
        .handle
        .as_ref()
        .ok_or_else(|| "replacement handle missing".to_string())?
        .subscribe()
        .map_err(|err| format!("{err:?}"))?;
    let new_handle = guard
        .take()
        .ok_or_else(|| "replacement handle missing".to_string())?;
    handle.send(SessionCommand::Shutdown);
    Ok((new_handle, events))
}

pub async fn handle_exit(handle: &SessionHandle, turn_running: bool) {
    if turn_running {
        wait_cancel_ack(handle).await;
    }
    if session_is_empty(handle).await {
        let _ = handle.delete().await;
    }
    handle.send(SessionCommand::Shutdown);
}

async fn session_is_empty(handle: &SessionHandle) -> bool {
    handle
        .items()
        .await
        .ok()
        .is_some_and(|items| chat::conversation_is_unused(&items))
}

async fn wait_cancel_ack(handle: &SessionHandle) {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: true,
        respond_to: tx,
    });
    let _ = rx.await;
}

async fn handle_copy_command(handle: &SessionHandle, view: &mut dyn SessionView) {
    let items = handle.items().await.unwrap_or_default();
    match copy_overlay_from_items(&items) {
        None => {
            if !view.set_copy_overlay(Some(CopyOverlay {
                selected: 0,
                items: Vec::new(),
            })) {
                view.system("no assistant reply to copy", SystemKind::Info);
            }
        }
        Some(overlay) => {
            let newest = overlay.items[0].clone();
            if !view.set_copy_overlay(Some(overlay)) {
                crate::tui::copy_text_best_effort(newest);
            }
        }
    }
}

fn handle_status_command(
    handle: &SessionHandle,
    permission: &InteractivePermission,
    snapshot: &StatusSnapshot,
    view: &mut dyn SessionView,
) {
    let overlay = status_overlay_from(
        &snapshot.model,
        permission.bypass(),
        permission.accept_edits(),
        snapshot.used_tokens,
        snapshot.context_window,
        snapshot.auto_compact_threshold_percent,
        &handle.session_id(),
        &handle.cwd(),
        dirs::home_dir().as_deref(),
        &snapshot.base_url,
    );
    if !view.set_status_overlay(Some(overlay.clone())) {
        for (label, value) in &overlay.lines {
            view.system(&format!("{label}  {value}"), SystemKind::Info);
        }
    }
}

fn current_only_catalog(current_model: &str) -> ModelCatalogLoad {
    ModelCatalogLoad {
        entries: vec![ModelCatalogEntry {
            id: current_model.to_string(),
            name: current_model.to_string(),
            context_window: None,
            max_completion_tokens: None,
        }],
        warnings: Vec::new(),
    }
}

fn model_notice(view: &mut dyn SessionView, text: &str) {
    if view.hosts_extension_overlays() {
        view.toast(text, Duration::from_secs(2));
    } else {
        view.system(text, SystemKind::Error);
    }
}

fn reload_model_catalog(
    path: Option<&Path>,
    current_model: &str,
    catalog: &mut ModelCatalogLoad,
    view: &mut dyn SessionView,
) {
    let loaded = match path {
        None => Ok(current_only_catalog(current_model)),
        Some(path) => load_model_catalog(path, current_model),
    };
    match loaded {
        Ok(loaded) => {
            for warning in &loaded.warnings {
                model_notice(view, warning);
            }
            *catalog = loaded;
        }
        Err(err) => {
            model_notice(view, &format!("config.toml: {err}"));
            if catalog.entries.is_empty() {
                *catalog = current_only_catalog(current_model);
            }
        }
    }
}

fn dump_model_catalog(view: &mut dyn SessionView, overlay: &ModelOverlay) {
    for entry in &overlay.entries {
        let line = if entry.id == overlay.current {
            format!("› {}", entry.id)
        } else {
            entry.id.clone()
        };
        view.system(&line, SystemKind::Info);
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_model_command(
    handle: &SessionHandle,
    id: Option<String>,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    skills_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    config_path: Option<&Path>,
    catalog: &mut ModelCatalogLoad,
    status: &mut StatusSnapshot,
    view: &mut dyn SessionView,
) {
    match id {
        None => {
            reload_model_catalog(config_path, &status.model, catalog, view);
            let overlay = model_overlay_from(catalog, &status.model);
            if !view.set_model_overlay(Some(overlay.clone())) {
                dump_model_catalog(view, &overlay);
            }
        }
        Some(id) => {
            apply_model_id(
                handle, &id, queue, compact_rx, rewind_rx, skills_rx, catalog, status, view,
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_model_id(
    handle: &SessionHandle,
    id: &str,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    skills_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    catalog: &ModelCatalogLoad,
    status: &mut StatusSnapshot,
    view: &mut dyn SessionView,
) {
    if id == status.model {
        let _ = view.set_model_overlay(None);
        return;
    }
    let Some(entry) = catalog.entries.iter().find(|entry| entry.id == id).cloned() else {
        model_notice(view, "unknown model");
        return;
    };
    if session_busy(queue, compact_rx, rewind_rx) || skills_rx.is_some() {
        model_notice(view, "busy");
        return;
    }
    match handle
        .set_model(
            entry.id.clone(),
            entry.context_window,
            entry.max_completion_tokens,
        )
        .await
    {
        Ok(()) => {
            status.model = entry.id.clone();
            view.set_model(&entry.id);
            if let Some(window) = entry.context_window {
                status.context_window = window;
                view.set_context_window(window);
            }
            let _ = view.set_model_overlay(None);
            if !view.hosts_extension_overlays() {
                view.system(&format!("model {}", entry.id), SystemKind::Info);
            }
        }
        Err(err) if err == "busy" => model_notice(view, "busy"),
        Err(err) => model_notice(view, &err),
    }
}

async fn handle_rename_command(
    handle: &SessionHandle,
    title: Option<String>,
    reset: bool,
    view: &mut dyn SessionView,
) {
    if reset {
        persist_session_meta(
            handle,
            SessionMetaItem {
                title: None,
                manual: false,
            },
            "title reset",
            view,
        )
        .await;
        let _ = view.set_rename_overlay(None);
        return;
    }
    let Some(title) = title.filter(|title| !title.is_empty()) else {
        let items = handle.items().await.unwrap_or_default();
        let overlay = rename_overlay_from(&handle.session_path(), &items);
        if !view.set_rename_overlay(Some(overlay.clone())) {
            view.system(&format!("title: {}", overlay.buffer), SystemKind::Info);
            view.system(
                &format!("usage: {}", crate::input::RENAME_USAGE),
                SystemKind::Info,
            );
        }
        return;
    };
    let title: String = title
        .chars()
        .take(chat::SESSION_PREVIEW_TITLE_CHARS)
        .collect();
    persist_session_meta(
        handle,
        SessionMetaItem {
            title: Some(title),
            manual: true,
        },
        "renamed",
        view,
    )
    .await;
    let _ = view.set_rename_overlay(None);
}

fn handle_queue_command(queue: &PromptQueueView, view: &mut dyn SessionView) {
    if queue.queued.is_empty() {
        if view.hosts_extension_overlays() {
            view.toast("queue empty", Duration::from_secs(2));
        } else {
            view.system("queue empty", SystemKind::Info);
        }
        return;
    }
    if !view.set_queue_pane(Some(QueuePane { selected: 0 })) {
        for (index, item) in queue.queued.iter().enumerate() {
            view.system(
                &format!("{}. {}", index + 1, item.preview),
                SystemKind::Info,
            );
        }
    }
}

async fn persist_session_meta(
    handle: &SessionHandle,
    meta: SessionMetaItem,
    toast: &str,
    view: &mut dyn SessionView,
) {
    match handle.push_item(ConversationItem::SessionMeta(meta)).await {
        Ok(()) => view.toast(toast, Duration::from_secs(2)),
        Err(err) => view.system(&format!("rename failed: {err}"), SystemKind::Error),
    }
}

fn show_help(view: &mut dyn SessionView, session_id: &str) {
    if view.set_help_overlay(Some(HelpOverlay {
        session_id: session_id.to_string(),
        selected: 0,
    })) {
        return;
    }
    view.system(&format!("session {session_id}"), SystemKind::Info);
    for entry in slash_commands() {
        view.system(
            &format!("  {:<16} {}", entry.command, entry.help),
            SystemKind::Info,
        );
    }
}

fn show_rewind_report(view: &mut dyn SessionView, report: &RewindReport) {
    if report.message == "rewound" {
        view.toast("rewound", Duration::from_secs(2));
    } else if !report.message.is_empty() {
        view.system(&report.message, SystemKind::Error);
    }
    if !report.restored.is_empty() {
        view.system("restored:", SystemKind::Info);
        for path in &report.restored {
            view.system(&format!("  {}", path.display()), SystemKind::Info);
        }
    }
    if !report.deleted.is_empty() {
        view.system("deleted:", SystemKind::Info);
        for path in &report.deleted {
            view.system(&format!("  {}", path.display()), SystemKind::Info);
        }
    }
    if !report.conflicts.is_empty() {
        view.system("conflicts (files were not changed):", SystemKind::Info);
        for conflict in &report.conflicts {
            view.system(
                &format!("  {} ({:?})", conflict.path.display(), conflict.kind),
                SystemKind::Info,
            );
        }
    }
    if report.recovered_transaction {
        view.system(
            "recovered an incomplete rewind transaction",
            SystemKind::Info,
        );
    }
}

pub(crate) fn resume_picker_entries(current: &Path) -> Result<Vec<SessionPickerEntry>, String> {
    let dir = current
        .parent()
        .ok_or_else(|| "no session directory".to_string())?;
    let paths = chat::list_session_paths(dir).map_err(|err| err.to_string())?;
    let now = std::time::SystemTime::now();
    Ok(paths
        .into_iter()
        .filter(|path| path != current)
        .filter_map(|path| {
            let meta = chat::session_picker_meta(&path)?;
            let modified = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .unwrap_or(now);
            Some(SessionPickerEntry {
                id: chat::session_file_id(&path),
                created_at: meta.created_at,
                git_branch: meta.git_branch,
                path,
                title: meta.title,
                detail: chat::format_time_ago(modified, now),
                modified,
            })
        })
        .collect())
}

pub(crate) fn open_session_picker(view: &mut dyn SessionView, current: &Path) {
    match resume_picker_entries(current) {
        Ok(entries) if entries.is_empty() => {
            view.set_session_picker(None);
            view.system("no previous session to resume", SystemKind::Info);
        }
        Ok(entries) => view.set_session_picker(Some(&entries)),
        Err(err) => view.system(&err, SystemKind::Error),
    }
}

#[derive(Clone, Copy, Default)]
enum AfterCancel {
    #[default]
    None,
    Exit(i32),
    Delete,
}

fn request_cancel(handle: &SessionHandle, cancel_ack: &mut Option<oneshot::Receiver<()>>) {
    if cancel_ack.is_none() {
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue: true,
            respond_to: tx,
        });
        *cancel_ack = Some(rx);
    }
}

fn remember_exit_after_cancel(after_cancel: &mut AfterCancel, code: i32) {
    if !matches!(after_cancel, AfterCancel::Delete) {
        *after_cancel = AfterCancel::Exit(code);
    }
}

async fn apply_after_cancel(
    after_cancel: &mut AfterCancel,
    handle: &SessionHandle,
    delete_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
) -> Option<i32> {
    match std::mem::take(after_cancel) {
        AfterCancel::None => None,
        AfterCancel::Exit(code) => {
            handle_exit(handle, false).await;
            Some(code)
        }
        AfterCancel::Delete => {
            start_delete(handle, delete_rx);
            None
        }
    }
}

fn apply_replaced_session_to_view(
    view: &mut dyn SessionView,
    queue: &PromptQueueView,
    items: &[ConversationItem],
) {
    view.set_queue(queue);
    view.set_permission_ask(None);
    view.set_rewind_overlay(None);
    view.set_delete_overlay(None);
    let _ = view.set_mcps_overlay(None);
    let _ = view.set_skills_overlay(None);
    let _ = view.set_help_overlay(None);
    view.set_session_picker(None);
    let _ = view.set_copy_overlay(None);
    let _ = view.set_status_overlay(None);
    let _ = view.set_model_overlay(None);
    let _ = view.set_rename_overlay(None);
    let _ = view.set_queue_pane(None);
    view.replace_items(items);
    view.reset_usage();
    view.set_ui_operation(None);
    view.set_session_replace_pending(false);
}

fn send_prompt(handle: &SessionHandle, text: String) -> String {
    let prompt_id = uuid::Uuid::now_v7().to_string();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: prompt_id.clone(),
        text,
        respond_to: tx,
    });
    tokio::spawn(async move {
        let _ = rx.await;
    });
    prompt_id
}

fn submit_skill_turn(
    handle: &SessionHandle,
    queue: &mut PromptQueueView,
    view: &mut dyn SessionView,
    name: String,
    args: String,
    original_input: String,
) {
    let submitted = handle.submit_skill(name.clone(), args, original_input.clone());
    view.echo_skill_user(&submitted.prompt_id, &name, &original_input);
    if !queue.busy() {
        view.begin_turn();
    }
    let prompt_id = submitted.prompt_id.clone();
    tokio::spawn(async move {
        let _ = submitted.completion.await;
    });
    queue.mark_submitted(prompt_id);
    view.set_queue(queue);
}

fn cached_skill<'a>(skills: &'a [SkillInfo], query: &str) -> Option<&'a SkillInfo> {
    let key = skills::normalize_skill_name(query);
    if key.is_empty() {
        None
    } else {
        skills.iter().find(|skill| skill.name == key)
    }
}

fn cached_skill_mut<'a>(skills: &'a mut [SkillInfo], query: &str) -> Option<&'a mut SkillInfo> {
    let key = skills::normalize_skill_name(query);
    if key.is_empty() {
        None
    } else {
        skills.iter_mut().find(|skill| skill.name == key)
    }
}

fn unknown_skill_parts(raw: &str) -> Option<(String, String)> {
    let rest = raw.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    match rest.split_once(char::is_whitespace) {
        Some((name, args)) if !name.is_empty() => {
            Some((name.to_string(), args.trim_start().to_string()))
        }
        None => Some((rest.to_string(), String::new())),
        _ => None,
    }
}

fn preview_skill_invoke(skills: &[SkillInfo], name: &str) -> Result<(), &'static str> {
    match cached_skill(skills, name) {
        Some(s) if s.enabled && s.user_invocable => Ok(()),
        Some(s) if !s.enabled => Err("skill is disabled"),
        Some(_) => Err("skill is not user-invocable"),
        None => Err("unknown skill"),
    }
}

fn is_removed_skill_slash(cmd: &str) -> bool {
    let Some(rest) = cmd.strip_prefix("/skill") else {
        return false;
    };
    rest.is_empty() || rest.starts_with(char::is_whitespace)
}

fn notify_user(view: &mut dyn SessionView, overlay_open: bool, text: &str, kind: SystemKind) {
    if overlay_open {
        view.toast(text, Duration::from_secs(2));
    } else {
        view.system(text, kind);
    }
}

fn report_skill_preview_error(
    view: &mut dyn SessionView,
    overlay_open: bool,
    name: &str,
    err: &'static str,
) {
    let message = if err == "unknown skill" {
        format!("unknown skill: {name}")
    } else {
        err.to_string()
    };
    notify_user(view, overlay_open, &message, SystemKind::Error);
}

fn mcp_tools_map(handle: &SessionHandle) -> BTreeMap<String, Vec<String>> {
    handle
        .mcp_snapshot()
        .as_ref()
        .map(mcp_tools_by_server)
        .unwrap_or_default()
}

fn clamp_selected(len: usize, selected: usize) -> usize {
    if len == 0 {
        0
    } else {
        selected.min(len - 1)
    }
}

fn build_mcps_overlay(
    servers: &[McpServerInfo],
    tools_by_server: &BTreeMap<String, Vec<String>>,
    selected_name: Option<&str>,
    expanded: BTreeSet<String>,
) -> McpsOverlay {
    let servers: Vec<McpsOverlayRow> = servers
        .iter()
        .map(|server| McpsOverlayRow {
            name: server.name.clone(),
            status: server.status,
            tool_count: server.tool_count,
            last_error: server.last_error.clone(),
            tools: tools_by_server
                .get(&server.name)
                .cloned()
                .unwrap_or_default(),
        })
        .collect();
    let selected = selected_name
        .and_then(|name| servers.iter().position(|row| row.name == name))
        .unwrap_or(0);
    let expanded = expanded
        .into_iter()
        .filter(|name| servers.iter().any(|row| &row.name == name))
        .collect();
    McpsOverlay {
        selected: clamp_selected(servers.len(), selected),
        expanded,
        servers,
    }
}

fn skills_item_key(item: &SkillsOverlayItem) -> String {
    match item {
        SkillsOverlayItem::Skill { skill, .. } => format!("s:{}", skill.name),
        SkillsOverlayItem::Diagnostic(diagnostic) => {
            format!("d:{}", diagnostic.path.display())
        }
    }
}

fn build_skills_overlay(
    skills: &[SkillInfo],
    diagnostics: &[SkillDiagnostic],
    selected_key: Option<&str>,
    user_dir: Option<&Path>,
    home: Option<&Path>,
) -> SkillsOverlay {
    let items: Vec<SkillsOverlayItem> = skills
        .iter()
        .cloned()
        .map(|skill| {
            let group = classify_skill_source(Path::new(&skill.source), user_dir, home);
            SkillsOverlayItem::Skill { skill, group }
        })
        .chain(
            diagnostics
                .iter()
                .cloned()
                .map(SkillsOverlayItem::Diagnostic),
        )
        .collect();
    let selected = selected_key
        .and_then(|key| items.iter().position(|item| skills_item_key(item) == key))
        .unwrap_or(0);
    SkillsOverlay {
        selected: clamp_selected(items.len(), selected),
        items,
    }
}

fn open_mcps_overlay(
    view: &mut dyn SessionView,
    servers: &[McpServerInfo],
    tools_by_server: &BTreeMap<String, Vec<String>>,
    overlays: &mut McpsSkillsUi,
) {
    let overlay = build_mcps_overlay(servers, tools_by_server, None, BTreeSet::new());
    let hosted = view.set_mcps_overlay(Some(overlay.clone()));
    let _ = view.set_skills_overlay(None);
    overlays.skills = None;
    overlays.skills_open = false;
    if hosted {
        overlays.mcps = Some(overlay);
        overlays.mcps_open = true;
    } else {
        overlays.mcps = None;
        overlays.mcps_open = false;
        for line in format_mcp_status(servers) {
            view.system(&line, SystemKind::Info);
        }
    }
}

fn refresh_mcps_overlay(
    view: &mut dyn SessionView,
    servers: &[McpServerInfo],
    tools_by_server: &BTreeMap<String, Vec<String>>,
    overlays: &mut McpsSkillsUi,
) {
    overlays.sync_from_view(view);
    if !overlays.mcps_open {
        return;
    }
    let (selected_name, expanded) = overlays
        .mcps
        .as_ref()
        .map(|overlay| {
            (
                overlay
                    .servers
                    .get(overlay.selected)
                    .map(|row| row.name.clone()),
                overlay.expanded.clone(),
            )
        })
        .unwrap_or((None, BTreeSet::new()));
    let overlay = build_mcps_overlay(servers, tools_by_server, selected_name.as_deref(), expanded);
    let hosted = view.set_mcps_overlay(Some(overlay.clone()));
    overlays.mcps_open = hosted;
    overlays.mcps = hosted.then_some(overlay);
}

fn open_skills_overlay(
    view: &mut dyn SessionView,
    skills: &[SkillInfo],
    diagnostics: &[SkillDiagnostic],
    cwd: &Path,
    home: Option<&Path>,
    user_dir: Option<&Path>,
    skill_home: Option<&Path>,
    overlays: &mut McpsSkillsUi,
) {
    let overlay = build_skills_overlay(skills, diagnostics, None, user_dir, skill_home);
    let hosted = view.set_skills_overlay(Some(overlay.clone()));
    let _ = view.set_mcps_overlay(None);
    overlays.mcps = None;
    overlays.mcps_open = false;
    if hosted {
        overlays.skills = Some(overlay);
        overlays.skills_open = true;
    } else {
        overlays.skills = None;
        overlays.skills_open = false;
        for line in format_skills_status(skills, diagnostics, cwd, home) {
            view.system(&line, SystemKind::Info);
        }
    }
}

fn refresh_skills_overlay(
    view: &mut dyn SessionView,
    skills: &[SkillInfo],
    diagnostics: &[SkillDiagnostic],
    user_dir: Option<&Path>,
    skill_home: Option<&Path>,
    overlays: &mut McpsSkillsUi,
) {
    overlays.sync_from_view(view);
    if !overlays.skills_open {
        return;
    }
    let selected_key = overlays
        .skills
        .as_ref()
        .and_then(|overlay| overlay.items.get(overlay.selected).map(skills_item_key));
    let overlay = build_skills_overlay(
        skills,
        diagnostics,
        selected_key.as_deref(),
        user_dir,
        skill_home,
    );
    let hosted = view.set_skills_overlay(Some(overlay.clone()));
    overlays.skills_open = hosted;
    overlays.skills = hosted.then_some(overlay);
}

fn start_mcp_reconnect(
    handle: &SessionHandle,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    mcp_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    overlays: &McpsSkillsUi,
    view: &mut dyn SessionView,
    server: String,
) {
    if session_busy(queue, compact_rx, rewind_rx)
        || handle.extension_snapshot().in_flight.is_some()
        || mcp_rx.is_some()
    {
        notify_user(view, overlays.mcps_open, "busy", SystemKind::Error);
        return;
    }
    let submitted = handle.submit_mcp_reconnect(server.clone());
    *mcp_rx = Some(submitted.completion);
    notify_user(
        view,
        overlays.mcps_open,
        &format!("reconnecting {server}"),
        SystemKind::Info,
    );
}

fn finish_skills_reload(
    view: &mut dyn SessionView,
    skills: &[SkillInfo],
    diagnostics: &[SkillDiagnostic],
    cwd: &Path,
    home: Option<&Path>,
    user_dir: Option<&Path>,
    skill_home: Option<&Path>,
    overlays: &mut McpsSkillsUi,
    result: Result<(), String>,
) {
    overlays.sync_from_view(view);
    match result {
        Ok(()) => {
            if overlays.skills_open {
                notify_user(view, true, "skills reloaded", SystemKind::Info);
                refresh_skills_overlay(view, skills, diagnostics, user_dir, skill_home, overlays);
            } else {
                notify_user(view, false, "skills reloaded", SystemKind::Info);
                if !view.hosts_extension_overlays() {
                    for line in format_skills_status(skills, diagnostics, cwd, home) {
                        view.system(&line, SystemKind::Info);
                    }
                }
            }
        }
        Err(err) => notify_user(view, overlays.skills_open, &err, SystemKind::Error),
    }
}

fn start_skills_reload(
    handle: &SessionHandle,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    skills_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    overlays: &McpsSkillsUi,
    view: &mut dyn SessionView,
) {
    if session_busy(queue, compact_rx, rewind_rx)
        || handle.extension_snapshot().in_flight.is_some()
        || skills_rx.is_some()
    {
        notify_user(view, overlays.skills_open, "busy", SystemKind::Error);
        return;
    }
    let submitted = handle.submit_skills_reload();
    *skills_rx = Some(submitted.completion);
    notify_user(
        view,
        overlays.skills_open,
        "reloading skills",
        SystemKind::Info,
    );
}

fn try_invoke_skill(
    handle: &SessionHandle,
    queue: &mut PromptQueueView,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    skills_cache: &[SkillInfo],
    overlays: &mut McpsSkillsUi,
    view: &mut dyn SessionView,
    name: String,
    args: String,
    original_input: String,
) {
    if rewind_rx.is_some() {
        view.system(reject_rewind_message(true), SystemKind::Error);
        return;
    }
    match preview_skill_invoke(skills_cache, &name) {
        Ok(()) => {
            overlays.close(view);
            let canonical = skills::normalize_skill_name(&name);
            let invoke_name = if canonical.is_empty() {
                name
            } else {
                canonical
            };
            submit_skill_turn(handle, queue, view, invoke_name, args, original_input);
        }
        Err(err) => report_skill_preview_error(view, overlays.skills_open, &name, err),
    }
}

fn toggle_skill_enabled(
    handle: &SessionHandle,
    queue: &PromptQueueView,
    compact_rx: &Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &Option<oneshot::Receiver<RewindReport>>,
    skills_rx: &Option<oneshot::Receiver<Result<(), String>>>,
    skill_toggle_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skills_cache: &mut [SkillInfo],
    overlays: &mut McpsSkillsUi,
    config_path: Option<&Path>,
    user_dir: Option<&Path>,
    skill_home: Option<&Path>,
    view: &mut dyn SessionView,
    name: String,
) {
    if session_busy(queue, compact_rx, rewind_rx)
        || skills_rx.is_some()
        || skill_toggle_rx.is_some()
    {
        notify_user(view, overlays.skills_open, "busy", SystemKind::Error);
        return;
    }
    let Some(path) = config_path else {
        notify_user(
            view,
            overlays.skills_open,
            "no user config path",
            SystemKind::Error,
        );
        return;
    };
    let canonical = {
        let key = skills::normalize_skill_name(&name);
        if key.is_empty() {
            name.clone()
        } else {
            key
        }
    };
    let enabled = cached_skill(skills_cache, &canonical)
        .map(|skill| skill.enabled)
        .unwrap_or(true);
    if let Err(err) = write_skills_disabled(path, &canonical, !enabled) {
        notify_user(
            view,
            overlays.skills_open,
            &err.to_string(),
            SystemKind::Error,
        );
        return;
    }
    if let Some(skill) = cached_skill_mut(skills_cache, &canonical) {
        skill.enabled = !enabled;
    }
    view.set_skill_slash_entries(&skill_slash_entries(skills_cache));
    if overlays.skills_open {
        refresh_skills_overlay(
            view,
            skills_cache,
            &handle.skills_diagnostics(),
            user_dir,
            skill_home,
            overlays,
        );
    }
    let submitted = handle.submit_set_skill_enabled(canonical.clone(), !enabled);
    *skill_toggle_rx = Some(submitted.completion);
}

fn start_rewind(
    handle: &SessionHandle,
    target: Option<u64>,
    rewind_rx: &mut Option<oneshot::Receiver<RewindReport>>,
) {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    *rewind_rx = Some(rx);
}

fn start_delete(
    handle: &SessionHandle,
    delete_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
) {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Delete { respond_to: tx });
    *delete_rx = Some(rx);
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_input(
    input: InputEvent,
    handle: &mut SessionHandle,
    permission: &Arc<InteractivePermission>,
    queue: &mut PromptQueueView,
    active_ask: &mut Option<PermissionAsk>,
    cancel_ack: &mut Option<oneshot::Receiver<()>>,
    compact_rx: &mut Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &mut Option<oneshot::Receiver<RewindReport>>,
    mcp_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    mcp_cache: &[McpServerInfo],
    skills_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skill_toggle_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skills_cache: &mut [SkillInfo],
    overlays: &mut McpsSkillsUi,
    config_path: Option<&Path>,
    delete_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    delete_overlay_open: &mut bool,
    pending_rewind: &mut Option<PendingRewind>,
    after_cancel: &mut AfterCancel,
    pending_line: &mut Option<String>,
    replace_phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
    status: &mut StatusSnapshot,
    catalog: &mut ModelCatalogLoad,
    skill_user_dir: Option<&Path>,
    skill_home: Option<&Path>,
    view: &mut dyn SessionView,
) -> Option<i32> {
    match input {
        InputEvent::Line(line) => {
            if replace_phase.is_some() || delete_pending(delete_rx, after_cancel) {
                view.toast("session operation in progress", Duration::from_secs(2));
                return None;
            }
            handle_line(
                line,
                handle,
                permission,
                queue,
                active_ask,
                cancel_ack,
                compact_rx,
                rewind_rx,
                mcp_rx,
                mcp_cache,
                skills_rx,
                skills_cache,
                overlays,
                config_path,
                delete_overlay_open,
                pending_rewind,
                after_cancel,
                pending_line,
                replace_phase,
                factory,
                status,
                catalog,
                skill_user_dir,
                skill_home,
                view,
            )
            .await
        }
        InputEvent::RewindConfirm { target } => {
            *pending_rewind = None;
            view.set_rewind_overlay(None);
            if session_busy(queue, compact_rx, rewind_rx) {
                view.system(
                    reject_rewind_message(rewind_rx.is_some()),
                    SystemKind::Error,
                );
                return None;
            }
            start_rewind(handle, Some(target), rewind_rx);
            None
        }
        InputEvent::RewindCancel => {
            *pending_rewind = None;
            view.set_rewind_overlay(None);
            None
        }
        InputEvent::DeleteConfirm => {
            *delete_overlay_open = false;
            view.set_delete_overlay(None);
            overlays.close(view);
            if rewind_rx.is_some() {
                view.system("cannot delete while rewind is running", SystemKind::Error);
                return None;
            }
            if delete_rx.is_some() {
                view.toast("delete already in progress", Duration::from_secs(2));
                return None;
            }
            if cancellable_busy(queue, compact_rx) {
                request_cancel(handle, cancel_ack);
                *after_cancel = AfterCancel::Delete;
                if queue.busy() {
                    view.set_cancelling();
                }
            } else {
                start_delete(handle, delete_rx);
            }
            None
        }
        InputEvent::DeleteCancel => {
            *delete_overlay_open = false;
            view.set_delete_overlay(None);
            None
        }
        InputEvent::DeleteListedSession(path) => {
            if replace_phase.is_some() || delete_pending(delete_rx, after_cancel) {
                view.toast("session operation in progress", Duration::from_secs(2));
                return None;
            }
            if path == handle.session_path() {
                view.toast("already on this session", Duration::from_secs(2));
                return None;
            }
            match chat::remove_session_artifacts(&path).await {
                Ok(()) => {
                    view.toast("session deleted", Duration::from_secs(2));
                    open_session_picker(view, &handle.session_path());
                }
                Err(err) => view.system(&err.to_string(), SystemKind::Error),
            }
            None
        }
        InputEvent::ResumeSession(path) => {
            view.set_session_picker(None);
            if replace_phase.is_some() || delete_pending(delete_rx, after_cancel) {
                view.toast("session operation in progress", Duration::from_secs(2));
                return None;
            }
            if path == handle.session_path() {
                view.toast("already on this session", Duration::from_secs(2));
                return None;
            }
            let abandon_path = session_is_empty(handle)
                .await
                .then(|| handle.session_path());
            request_session_replace(
                SessionReplaceRequest {
                    operation: UiOperation::LoadingSession,
                    resume_path: Some(path),
                    abandon_path,
                },
                handle,
                queue,
                compact_rx,
                rewind_rx,
                cancel_ack,
                replace_phase,
                factory,
                overlays,
                view,
            );
            None
        }
        InputEvent::McpsReconnect { server } => {
            start_mcp_reconnect(
                handle, queue, compact_rx, rewind_rx, mcp_rx, overlays, view, server,
            );
            None
        }
        InputEvent::SkillsReload => {
            start_skills_reload(
                handle, queue, compact_rx, rewind_rx, skills_rx, overlays, view,
            );
            None
        }
        InputEvent::SkillsToggle { name } => {
            toggle_skill_enabled(
                handle,
                queue,
                compact_rx,
                rewind_rx,
                skills_rx,
                skill_toggle_rx,
                skills_cache,
                overlays,
                config_path,
                skill_user_dir,
                skill_home,
                view,
                name,
            );
            None
        }
        InputEvent::QueueRemove(prompt_id) => {
            handle.queue_remove(prompt_id);
            None
        }
        InputEvent::QueueReorder { prompt_id, delta } => {
            handle.queue_reorder(prompt_id, delta);
            None
        }
        InputEvent::QueueTake(prompt_id) => {
            let had_draft = !view.input_is_empty();
            if let Ok(Some(text)) = handle.queue_take(prompt_id).await {
                view.set_input(&text);
                if had_draft {
                    view.toast("replaced draft", Duration::from_secs(2));
                }
                let _ = view.set_queue_pane(None);
            }
            None
        }
        InputEvent::QueueSendNow(prompt_id) => {
            handle.queue_send_now(prompt_id);
            let _ = view.set_queue_pane(None);
            None
        }
        InputEvent::CtrlC => {
            if pending_rewind.take().is_some() {
                view.set_rewind_overlay(None);
                return None;
            }
            if active_ask.is_some() {
                dismiss_delete_overlay(delete_overlay_open, view);
            } else if std::mem::take(delete_overlay_open) {
                view.set_delete_overlay(None);
                return None;
            }
            if matches!(after_cancel, AfterCancel::Delete) {
                *after_cancel = AfterCancel::None;
                return None;
            }
            if delete_rx.is_some() {
                return None;
            }
            if rewind_rx.is_some() {
                view.toast("rewind cannot be stopped", Duration::from_secs(2));
                return None;
            }
            if matches!(replace_phase, Some(SessionReplacePhase::Creating { .. })) {
                return None;
            }
            let had_ask = active_ask.is_some();
            let connecting = handle.extension_snapshot().in_flight.is_some();
            let extension_busy = connecting || mcp_rx.is_some() || skills_rx.is_some();
            let busy = cancellable_busy(queue, compact_rx) || had_ask || extension_busy;
            if !busy && !view.input_is_empty() {
                view.clear_input();
            } else if let Some(code) = handle_ctrl_c(
                handle,
                active_ask,
                cancel_ack,
                cancellable_busy(queue, compact_rx) || extension_busy,
            ) {
                return Some(code);
            } else {
                if had_ask {
                    view.set_permission_ask(None);
                }
                if had_ask || queue.busy() {
                    view.set_cancelling();
                }
            }
            None
        }
        InputEvent::Eof => {
            if rewind_rx.is_some() {
                remember_exit_after_cancel(after_cancel, 0);
                return None;
            }
            if delete_pending(delete_rx, after_cancel) {
                return None;
            }
            handle_exit(handle, cancellable_busy(queue, compact_rx)).await;
            Some(0)
        }
        InputEvent::Error(message) => {
            view.system(&message, SystemKind::Error);
            if rewind_rx.is_some() {
                remember_exit_after_cancel(after_cancel, 1);
                return None;
            }
            if delete_pending(delete_rx, after_cancel) {
                return None;
            }
            handle_exit(handle, cancellable_busy(queue, compact_rx)).await;
            Some(1)
        }
    }
}

fn handle_ctrl_c(
    handle: &SessionHandle,
    active_ask: &mut Option<PermissionAsk>,
    cancel_ack: &mut Option<oneshot::Receiver<()>>,
    turn_running: bool,
) -> Option<i32> {
    if cancel_ack.is_some() {
        return Some(1);
    }
    let had_ask = if let Some(ask) = active_ask.take() {
        let _ = ask.reply.send(PermissionDecision::Cancelled);
        true
    } else {
        false
    };
    if had_ask || turn_running {
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue: true,
            respond_to: tx,
        });
        *cancel_ack = Some(rx);
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn handle_line(
    line: String,
    handle: &mut SessionHandle,
    permission: &Arc<InteractivePermission>,
    queue: &mut PromptQueueView,
    active_ask: &mut Option<PermissionAsk>,
    cancel_ack: &mut Option<oneshot::Receiver<()>>,
    compact_rx: &mut Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &mut Option<oneshot::Receiver<RewindReport>>,
    mcp_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    mcp_cache: &[McpServerInfo],
    skills_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skills_cache: &[SkillInfo],
    overlays: &mut McpsSkillsUi,
    config_path: Option<&Path>,
    delete_overlay_open: &mut bool,
    pending_rewind: &mut Option<PendingRewind>,
    after_cancel: &mut AfterCancel,
    pending_line: &mut Option<String>,
    replace_phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
    status: &mut StatusSnapshot,
    catalog: &mut ModelCatalogLoad,
    skill_user_dir: Option<&Path>,
    skill_home: Option<&Path>,
    view: &mut dyn SessionView,
) -> Option<i32> {
    if let Some(PendingRewind { target }) = *pending_rewind {
        match line.trim() {
            "y" | "Y" => {
                *pending_rewind = None;
                view.set_rewind_overlay(None);
                start_rewind(handle, Some(target), rewind_rx);
            }
            "n" | "N" => {
                *pending_rewind = None;
                view.set_rewind_overlay(None);
            }
            _ => {}
        }
        return None;
    }

    if active_ask.is_some() {
        dismiss_delete_overlay(delete_overlay_open, view);
        let grant = active_ask.as_ref().and_then(|ask| ask.grant.clone());
        let decision = match line.trim() {
            "y" | "Y" => PermissionDecision::Allow,
            "a" | "A" => {
                if let Some(g) = grant {
                    permission.grant(g);
                }
                PermissionDecision::Allow
            }
            "w" | "W" => {
                permission.set_bypass(true);
                view.set_permission_mode(permission.bypass(), permission.accept_edits());
                PermissionDecision::Allow
            }
            "n" | "N" => PermissionDecision::Deny,
            _ => return None,
        };
        if let Some(ask) = active_ask.take() {
            let allowed = decision != PermissionDecision::Deny;
            let _ = ask.reply.send(decision);
            view.permission_resolved(allowed);
        }
        return None;
    }

    if let Some(part) = split_continuation(&line) {
        *pending_line = Some(match pending_line.take() {
            Some(buf) => format!("{buf}\n{part}"),
            None => part,
        });
        return None;
    }

    let text = match pending_line.take() {
        Some(buf) => format!("{buf}\n{line}"),
        None => line,
    };

    match parse_input(&text) {
        ParsedInput::Empty => {}
        ParsedInput::Prompt(text) => {
            if rewind_rx.is_some() {
                view.system(reject_rewind_message(true), SystemKind::Error);
                return None;
            }
            view.echo_user(&text);
            if !queue.busy() {
                view.begin_turn();
            }
            let prompt_id = send_prompt(handle, text);
            queue.mark_submitted(prompt_id);
            view.set_queue(queue);
        }
        ParsedInput::Slash(SlashCommand::Help) => {
            show_help(view, &handle.session_id());
        }
        ParsedInput::Slash(SlashCommand::AlwaysApprove) => {
            permission.set_bypass(!permission.bypass());
            view.set_permission_mode(permission.bypass(), permission.accept_edits());
            view.system(
                if permission.bypass() {
                    "auto-approve enabled"
                } else {
                    "auto-approve disabled"
                },
                SystemKind::Info,
            );
        }
        ParsedInput::Slash(SlashCommand::AcceptEdits) => {
            permission.set_accept_edits(!permission.accept_edits());
            view.set_permission_mode(permission.bypass(), permission.accept_edits());
            view.system(
                if permission.accept_edits() {
                    "accept-edits enabled"
                } else {
                    "accept-edits disabled"
                },
                SystemKind::Info,
            );
        }
        ParsedInput::Slash(SlashCommand::Resume) => {
            open_session_picker(view, &handle.session_path());
        }
        ParsedInput::Slash(SlashCommand::Compact { focus }) => {
            if session_busy(queue, compact_rx, rewind_rx) {
                view.system(
                    reject_compact_message(compact_rx.is_some()),
                    SystemKind::Error,
                );
                return None;
            }
            let (tx, rx) = oneshot::channel();
            handle.send(SessionCommand::Compact {
                focus,
                respond_to: tx,
            });
            *compact_rx = Some(rx);
        }
        ParsedInput::Slash(SlashCommand::Rewind { target }) => {
            if session_busy(queue, compact_rx, rewind_rx) {
                view.system(
                    reject_rewind_message(rewind_rx.is_some()),
                    SystemKind::Error,
                );
                return None;
            }
            let target = match target {
                None => None,
                Some(raw) => match raw.parse::<u64>() {
                    Ok(value) => Some(value),
                    Err(_) => {
                        view.system("unknown command: /rewind", SystemKind::Info);
                        return None;
                    }
                },
            };
            let items = handle.items().await.unwrap_or_default();
            let picks = rewind_picks_from_items(&items);
            if picks.is_empty() {
                view.system("no rewind points recorded yet", SystemKind::Error);
                return None;
            }
            match target {
                None => {
                    let last = picks.last().expect("non-empty rewind picks").prompt_index;
                    *pending_rewind = Some(PendingRewind { target: last });
                    view.set_rewind_overlay(RewindOverlay::picker(picks));
                }
                Some(target) => {
                    let Some(pick) = picks.iter().find(|pick| pick.prompt_index == target) else {
                        view.system(
                            "rewind target is not present in the remaining conversation; it may have been compacted",
                            SystemKind::Error,
                        );
                        return None;
                    };
                    *pending_rewind = Some(PendingRewind { target });
                    view.set_rewind_overlay(Some(RewindOverlay::confirm(
                        target,
                        pick.preview.clone(),
                    )));
                }
            }
        }
        ParsedInput::Slash(SlashCommand::New | SlashCommand::Clear) => {
            if session_is_empty(handle).await {
                return None;
            }
            request_session_replace(
                SessionReplaceRequest {
                    operation: UiOperation::ClearingSession,
                    resume_path: None,
                    abandon_path: None,
                },
                handle,
                queue,
                compact_rx,
                rewind_rx,
                cancel_ack,
                replace_phase,
                factory,
                overlays,
                view,
            );
        }
        ParsedInput::Slash(SlashCommand::Delete) => {
            if rewind_rx.is_some() {
                view.system("cannot delete while rewind is running", SystemKind::Error);
            } else {
                *delete_overlay_open = true;
                view.set_delete_overlay(Some(DeleteOverlay::confirm()));
            }
        }
        ParsedInput::Slash(SlashCommand::Exit) => {
            if rewind_rx.is_some() {
                remember_exit_after_cancel(after_cancel, 0);
            } else if cancellable_busy(queue, compact_rx) {
                request_cancel(handle, cancel_ack);
                if queue.busy() {
                    view.set_cancelling();
                }
                remember_exit_after_cancel(after_cancel, 0);
            } else {
                handle_exit(handle, false).await;
                return Some(0);
            }
        }
        ParsedInput::Slash(SlashCommand::McpList) => {
            open_mcps_overlay(view, mcp_cache, &mcp_tools_map(handle), overlays);
        }
        ParsedInput::Slash(SlashCommand::McpReconnect(server)) => {
            start_mcp_reconnect(
                handle, queue, compact_rx, rewind_rx, mcp_rx, overlays, view, server,
            );
        }
        ParsedInput::Slash(SlashCommand::SkillsList) => {
            open_skills_overlay(
                view,
                skills_cache,
                &handle.skills_diagnostics(),
                &handle.cwd(),
                dirs::home_dir().as_deref(),
                skill_user_dir,
                skill_home,
                overlays,
            );
        }
        ParsedInput::Slash(SlashCommand::SkillsReload) => {
            start_skills_reload(
                handle, queue, compact_rx, rewind_rx, skills_rx, overlays, view,
            );
        }
        ParsedInput::Slash(SlashCommand::SkillInvoke { name, args }) => {
            try_invoke_skill(
                handle,
                queue,
                rewind_rx,
                skills_cache,
                overlays,
                view,
                name,
                args,
                text,
            );
        }
        ParsedInput::Slash(SlashCommand::Copy) => {
            handle_copy_command(handle, view).await;
        }
        ParsedInput::Slash(SlashCommand::Status) => {
            handle_status_command(handle, permission, status, view);
        }
        ParsedInput::Slash(SlashCommand::Model { id }) => {
            handle_model_command(
                handle,
                id,
                queue,
                compact_rx,
                rewind_rx,
                skills_rx,
                config_path,
                catalog,
                status,
                view,
            )
            .await;
        }
        ParsedInput::Slash(SlashCommand::Rename { title, reset }) => {
            handle_rename_command(handle, title, reset, view).await;
        }
        ParsedInput::Slash(SlashCommand::Queue) => {
            handle_queue_command(queue, view);
        }
        ParsedInput::Slash(SlashCommand::InvalidUsage { command, usage }) => {
            view.system(
                &format!("invalid usage for {command}; usage: {usage}"),
                SystemKind::Error,
            );
        }
        ParsedInput::Slash(SlashCommand::Unknown(cmd)) => {
            if is_removed_skill_slash(&cmd) {
                view.system(SKILL_GONE, SystemKind::Info);
                return None;
            }
            if let Some((name, args)) = unknown_skill_parts(&cmd) {
                if cached_skill(skills_cache, &name).is_some() {
                    try_invoke_skill(
                        handle,
                        queue,
                        rewind_rx,
                        skills_cache,
                        overlays,
                        view,
                        name,
                        args,
                        text,
                    );
                    return None;
                }
            }
            view.system(&format!("unknown command: {cmd}"), SystemKind::Info);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        load_config, session_policy_from_app_config, ApiBackend, AuthScheme, Cli, EnvSnapshot,
    };
    use clap::Parser;
    use protocol::ProviderScope;
    use sampler::derive_provider_scope;
    use shell::session_event_channel;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::timeout;
    use tools::{AtomicPermission, PolicyVerdict, ToolAccess};

    fn dummy_session_handle() -> (SessionHandle, mpsc::UnboundedReceiver<SessionCommand>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_event_tx, event_rx) = session_event_channel();
        (
            SessionHandle::from_parts(
                cmd_tx,
                event_rx,
                "test".into(),
                PathBuf::from("/tmp"),
                PathBuf::from("/tmp/test.jsonl"),
                Arc::new(AtomicPermission::deny_by_default()),
            ),
            cmd_rx,
        )
    }

    fn counting_hanging_factory(calls: Arc<AtomicUsize>) -> SessionFactory {
        Arc::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { std::future::pending().await })
        })
    }

    /// `/exit` during SessionReplacePhase is toasted and ignored; retry until idle.
    async fn exit_ui_after_session_replace(
        input_tx: mpsc::UnboundedSender<InputEvent>,
        ui: tokio::task::JoinHandle<i32>,
    ) -> i32 {
        timeout(Duration::from_secs(15), async move {
            let mut ui = ui;
            loop {
                tokio::select! {
                    biased;
                    res = &mut ui => return res.expect("ui task"),
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {
                        let _ = input_tx.send(InputEvent::Line("/exit".into()));
                    }
                }
            }
        })
        .await
        .expect("session UI should finish after replacement")
    }

    fn sample_replace_request() -> SessionReplaceRequest {
        SessionReplaceRequest {
            operation: UiOperation::ClearingSession,
            resume_path: None,
            abandon_path: None,
        }
    }

    #[test]
    fn session_replace_idle_enters_creating() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let phase = start_session_replace(
            sample_replace_request(),
            ReplaceBusy {
                queue: false,
                compact: false,
                rewind: false,
            },
            &factory,
        );
        assert!(
            matches!(phase, SessionReplacePhase::Creating { .. }),
            "idle /clear|/resume must start Creating immediately"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn session_replace_turn_enters_cancelling() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let phase = start_session_replace(
            sample_replace_request(),
            ReplaceBusy {
                queue: true,
                compact: false,
                rewind: false,
            },
            &factory,
        );
        assert!(matches!(phase, SessionReplacePhase::Cancelling(_)));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "busy turn must not create a session before cancel ack"
        );
    }

    #[test]
    fn session_replace_queue_enters_cancelling() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let phase = start_session_replace(
            sample_replace_request(),
            ReplaceBusy {
                queue: true,
                compact: false,
                rewind: false,
            },
            &factory,
        );
        assert!(matches!(phase, SessionReplacePhase::Cancelling(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn session_replace_compact_enters_cancelling() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let phase = start_session_replace(
            sample_replace_request(),
            ReplaceBusy {
                queue: false,
                compact: true,
                rewind: false,
            },
            &factory,
        );
        assert!(matches!(phase, SessionReplacePhase::Cancelling(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn session_replace_rewind_enters_waiting_for_operation() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let phase = start_session_replace(
            sample_replace_request(),
            ReplaceBusy {
                queue: false,
                compact: false,
                rewind: true,
            },
            &factory,
        );
        assert!(matches!(phase, SessionReplacePhase::WaitingForOperation(_)));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "rewind must not create a session or send work to the factory"
        );
    }

    #[test]
    fn session_replace_duplicate_cancel_ack_does_not_create_twice() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let mut phase = Some(SessionReplacePhase::Cancelling(sample_replace_request()));
        assert!(advance_cancelling_to_creating(&mut phase, &factory));
        assert!(matches!(phase, Some(SessionReplacePhase::Creating { .. })));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!advance_cancelling_to_creating(&mut phase, &factory));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn session_replace_duplicate_turn_ended_does_not_create_twice() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory = counting_hanging_factory(calls.clone());
        let mut phase = Some(SessionReplacePhase::Cancelling(sample_replace_request()));
        assert!(advance_cancelling_to_creating(&mut phase, &factory));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            !advance_cancelling_to_creating(&mut phase, &factory),
            "matching TurnEnded after cancel ack must not start a second factory call"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn apply_replaced_session_to_view_clears_permission_overlay() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        apply_replaced_session_to_view(&mut v, &PromptQueueView::default(), &[]);
        let y = Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(
            v.handle_crossterm(y).is_none(),
            "y after session replace must type into the box, not act as Allow"
        );
        assert!(!v.input_is_empty());
    }

    #[test]
    fn apply_replaced_session_to_view_clears_help_and_picker() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.set_help_overlay(Some(HelpOverlay {
            session_id: "sess-1".into(),
            selected: 0,
        })));
        apply_replaced_session_to_view(&mut v, &PromptQueueView::default(), &[]);
        let a = Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(v.handle_crossterm(a.clone()).is_none());
        assert!(
            !v.input_is_empty(),
            "help must close on session replace so typing goes to the input"
        );

        v.clear_input();
        v.set_session_picker(Some(&[SessionPickerEntry {
            path: PathBuf::from("/tmp/a.jsonl"),
            title: "A".into(),
            detail: "now".into(),
            modified: SystemTime::UNIX_EPOCH,
            id: None,
            created_at: None,
            git_branch: None,
        }]));
        apply_replaced_session_to_view(&mut v, &PromptQueueView::default(), &[]);
        assert!(v.handle_crossterm(a).is_none());
        assert!(
            !v.input_is_empty(),
            "picker must close on session replace so typing goes to the input"
        );
    }

    fn overlay_esc() -> crossterm::event::Event {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
    }

    fn sample_mcp_server(status: McpServerStatus, tool_count: usize) -> McpServerInfo {
        McpServerInfo {
            name: "docs".into(),
            status,
            tool_count,
            last_error: None,
        }
    }

    fn sample_skill() -> SkillInfo {
        SkillInfo {
            name: "review".into(),
            description: "Review the diff.".into(),
            path: PathBuf::from("/repo/.nanobuild/skills/review/SKILL.md"),
            base_directory: PathBuf::from("/repo/.nanobuild/skills/review"),
            source: "/repo/.nanobuild/skills".into(),
            hash: "h".into(),
            enabled: true,
            user_invocable: true,
            disable_model_invocation: false,
            argument_hint: None,
        }
    }

    #[test]
    fn build_skills_overlay_tags_user_dir_as_user_group() {
        let mut skill = sample_skill();
        skill.source = "/Users/me/.nanobuild/skills".into();
        let overlay = build_skills_overlay(
            &[skill],
            &[],
            None,
            Some(Path::new("/Users/me/.nanobuild")),
            Some(Path::new("/Users/me")),
        );
        match &overlay.items[0] {
            SkillsOverlayItem::Skill { group, .. } => {
                assert_eq!(*group, SkillModalGroup::User)
            }
            _ => panic!("expected skill"),
        }
    }

    #[test]
    fn preview_and_unknown_slash_normalize_skill_query() {
        let mut skill = sample_skill();
        skill.name = "presentations".into();
        let skills = vec![skill];
        assert_eq!(preview_skill_invoke(&skills, "Presentations"), Ok(()));
        let (name, args) = unknown_skill_parts("/Presentations extra").unwrap();
        assert_eq!(name, "Presentations");
        assert_eq!(args, "extra");
        assert!(
            cached_skill(&skills, &name).is_some(),
            "/Presentations must hit presentations in the cache"
        );
        assert!(cached_skill(&skills, "!!!").is_none());
    }

    #[test]
    fn refresh_mcps_overlay_after_esc_does_not_reopen() {
        let mut view = TuiView::headless_for_test(80, 24);
        let servers = vec![sample_mcp_server(McpServerStatus::Connecting, 0)];
        let tools = BTreeMap::new();
        let mut overlays = McpsSkillsUi::default();
        open_mcps_overlay(&mut view, &servers, &tools, &mut overlays);
        assert!(overlays.mcps_open);
        assert!(view.mcps_overlay_is_open());

        let updated = vec![sample_mcp_server(McpServerStatus::Ready, 2)];
        refresh_mcps_overlay(&mut view, &updated, &tools, &mut overlays);
        assert!(view.mcps_overlay_is_open());
        assert_eq!(
            overlays.mcps.as_ref().unwrap().servers[0].status,
            McpServerStatus::Ready
        );

        assert!(view.handle_crossterm(overlay_esc()).is_none());
        assert!(!view.mcps_overlay_is_open());
        refresh_mcps_overlay(&mut view, &updated, &tools, &mut overlays);
        assert!(!view.mcps_overlay_is_open());
        assert!(!overlays.mcps_open);
        assert!(overlays.mcps.is_none());
    }

    #[test]
    fn refresh_skills_overlay_after_esc_does_not_reopen() {
        let mut view = TuiView::headless_for_test(80, 24);
        let skills = vec![sample_skill()];
        let mut overlays = McpsSkillsUi::default();
        open_skills_overlay(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
            &mut overlays,
        );
        assert!(overlays.skills_open);
        assert!(view.skills_overlay_is_open());

        assert!(view.handle_crossterm(overlay_esc()).is_none());
        assert!(!view.skills_overlay_is_open());
        refresh_skills_overlay(&mut view, &skills, &[], None, None, &mut overlays);
        assert!(!view.skills_overlay_is_open());
        assert!(!overlays.skills_open);
        assert!(overlays.skills.is_none());
    }

    #[tokio::test]
    async fn skills_overlay_try_invoke_closes_only_on_preview_success() {
        let mut view = TuiView::headless_for_test(80, 24);
        let mut overlays = McpsSkillsUi::default();
        let mut disabled = sample_skill();
        disabled.enabled = false;
        open_skills_overlay(
            &mut view,
            &[disabled.clone()],
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
            &mut overlays,
        );
        assert!(view.skills_overlay_is_open());

        let (handle, _cmd_rx) = dummy_session_handle();
        let mut queue = PromptQueueView::default();
        let rewind_rx = None;
        try_invoke_skill(
            &handle,
            &mut queue,
            &rewind_rx,
            &[disabled],
            &mut overlays,
            &mut view,
            "review".into(),
            String::new(),
            "/skills review".into(),
        );
        assert!(
            view.skills_overlay_is_open(),
            "preview failure must keep the overlay open"
        );
        assert!(overlays.skills_open);

        let ready = sample_skill();
        open_skills_overlay(
            &mut view,
            &[ready.clone()],
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
            &mut overlays,
        );
        try_invoke_skill(
            &handle,
            &mut queue,
            &rewind_rx,
            &[ready],
            &mut overlays,
            &mut view,
            "review".into(),
            String::new(),
            "/skills review".into(),
        );
        assert!(
            !view.skills_overlay_is_open(),
            "preview success must close the overlay"
        );
        assert!(!overlays.skills_open);
        assert!(!overlays.mcps_open);
    }

    #[test]
    fn finish_skills_reload_does_not_open_closed_tui_overlay() {
        let mut view = TuiView::headless_for_test(80, 24);
        let skills = vec![sample_skill()];
        let mut overlays = McpsSkillsUi::default();
        finish_skills_reload(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
            &mut overlays,
            Ok(()),
        );
        assert!(
            !view.skills_overlay_is_open(),
            "typed /skills reload must not open the TUI picker"
        );
        assert!(!overlays.skills_open);
    }

    #[test]
    fn finish_skills_reload_does_not_steal_mcps_overlay() {
        let mut view = TuiView::headless_for_test(80, 24);
        let skills = vec![sample_skill()];
        let servers = vec![sample_mcp_server(McpServerStatus::Ready, 1)];
        let tools = BTreeMap::new();
        let mut overlays = McpsSkillsUi::default();
        open_skills_overlay(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
            &mut overlays,
        );
        assert!(view.handle_crossterm(overlay_esc()).is_none());
        open_mcps_overlay(&mut view, &servers, &tools, &mut overlays);
        assert!(view.mcps_overlay_is_open());
        assert!(!view.skills_overlay_is_open());

        finish_skills_reload(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
            &mut overlays,
            Ok(()),
        );
        assert!(
            view.mcps_overlay_is_open(),
            "reload completion must not replace an open MCP overlay"
        );
        assert!(!view.skills_overlay_is_open());
    }

    #[test]
    fn finish_skills_reload_keeps_open_skills_overlay() {
        let mut view = TuiView::headless_for_test(80, 24);
        let skills = vec![sample_skill()];
        let mut overlays = McpsSkillsUi::default();
        open_skills_overlay(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
            &mut overlays,
        );
        finish_skills_reload(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
            &mut overlays,
            Ok(()),
        );
        assert!(view.skills_overlay_is_open());
        assert!(overlays.skills_open);
    }

    #[tokio::test]
    async fn toggle_skill_enabled_optimistic_cache_blocks_invoke() {
        let mut view = TuiView::headless_for_test(80, 24);
        let mut overlays = McpsSkillsUi::default();
        let mut skills = vec![sample_skill()];
        open_skills_overlay(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
            &mut overlays,
        );
        let (handle, _cmd_rx) = dummy_session_handle();
        let queue = PromptQueueView::default();
        let compact_rx = None;
        let rewind_rx = None;
        let skills_rx = None;
        let mut skill_toggle_rx = None;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        toggle_skill_enabled(
            &handle,
            &queue,
            &compact_rx,
            &rewind_rx,
            &skills_rx,
            &mut skill_toggle_rx,
            &mut skills,
            &mut overlays,
            Some(config_path.as_path()),
            None,
            None,
            &mut view,
            "review".into(),
        );

        assert!(
            !skills[0].enabled,
            "disk write must flip the live catalog before the actor returns"
        );
        assert!(skill_toggle_rx.is_some());
        match overlays
            .skills
            .as_ref()
            .and_then(|overlay| overlay.items.first())
        {
            Some(SkillsOverlayItem::Skill { skill, .. }) => assert!(
                !skill.enabled,
                "open overlay must show the new badge before the actor returns"
            ),
            other => panic!("expected skill row, got {other:?}"),
        }

        let mut queue = PromptQueueView::default();
        try_invoke_skill(
            &handle,
            &mut queue,
            &rewind_rx,
            &skills,
            &mut overlays,
            &mut view,
            "review".into(),
            String::new(),
            "/skills review".into(),
        );
        assert!(
            view.skills_overlay_is_open(),
            "Enter after Space must see the disabled skill and keep the overlay"
        );
    }

    #[test]
    fn toggle_skill_enabled_in_flight_is_busy() {
        let mut view = TuiView::headless_for_test(80, 24);
        let mut overlays = McpsSkillsUi::default();
        let mut skills = vec![sample_skill()];
        open_skills_overlay(
            &mut view,
            &skills,
            &[],
            Path::new("/repo"),
            None,
            None,
            None,
            &mut overlays,
        );
        let (handle, _cmd_rx) = dummy_session_handle();
        let queue = PromptQueueView::default();
        let compact_rx = None;
        let rewind_rx = None;
        let skills_rx = None;
        let (tx, rx) = oneshot::channel();
        let mut skill_toggle_rx = Some(rx);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        toggle_skill_enabled(
            &handle,
            &queue,
            &compact_rx,
            &rewind_rx,
            &skills_rx,
            &mut skill_toggle_rx,
            &mut skills,
            &mut overlays,
            Some(config_path.as_path()),
            None,
            None,
            &mut view,
            "review".into(),
        );

        assert!(
            tx.send(Ok(())).is_ok(),
            "second Space must not drop the in-flight toggle oneshot"
        );
        assert!(
            !config_path.exists(),
            "busy toggle must not write the config"
        );
        assert!(
            skills[0].enabled,
            "busy toggle must not change the live catalog"
        );
    }

    struct ModelProbe {
        inner: NullView,
        toasts: Vec<String>,
        systems: Vec<String>,
        overlay: Option<ModelOverlay>,
        model: Option<String>,
        context_window: Option<u64>,
        hosted: bool,
    }

    impl ModelProbe {
        fn hosted() -> Self {
            Self {
                inner: NullView::default(),
                toasts: Vec::new(),
                systems: Vec::new(),
                overlay: None,
                model: None,
                context_window: None,
                hosted: true,
            }
        }

        fn null() -> Self {
            Self {
                hosted: false,
                ..Self::hosted()
            }
        }
    }

    impl SessionView for ModelProbe {
        fn echo_user(&mut self, text: &str) {
            self.inner.echo_user(text);
        }
        fn begin_turn(&mut self) {
            self.inner.begin_turn();
        }
        fn apply_event(&mut self, event: &SessionEvent) {
            self.inner.apply_event(event);
        }
        fn system(&mut self, text: &str, kind: SystemKind) {
            self.systems.push(text.to_string());
            self.inner.system(text, kind);
        }
        fn set_permission_ask(&mut self, ask: Option<(&str, &str)>) {
            self.inner.set_permission_ask(ask);
        }
        fn set_rewind_overlay(&mut self, overlay: Option<RewindOverlay>) {
            self.inner.set_rewind_overlay(overlay);
        }
        fn set_delete_overlay(&mut self, overlay: Option<DeleteOverlay>) {
            self.inner.set_delete_overlay(overlay);
        }
        fn permission_resolved(&mut self, allowed: bool) {
            self.inner.permission_resolved(allowed);
        }
        fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool) {
            self.inner.set_permission_mode(bypass, accept_edits);
        }
        fn set_cancelling(&mut self) {
            self.inner.set_cancelling();
        }
        fn set_queue(&mut self, queue: &PromptQueueView) {
            self.inner.set_queue(queue);
        }
        fn set_model(&mut self, model: &str) {
            self.model = Some(model.to_string());
            self.inner.set_model(model);
        }
        fn set_header(&mut self, branch: Option<&str>, cwd: &Path) {
            self.inner.set_header(branch, cwd);
        }
        fn set_context_window(&mut self, window: u64) {
            self.context_window = Some(window);
            self.inner.set_context_window(window);
        }
        fn replace_items(&mut self, items: &[ConversationItem]) {
            self.inner.replace_items(items);
        }
        fn reset_usage(&mut self) {
            self.inner.reset_usage();
        }
        fn tick(&mut self, now: Instant) {
            self.inner.tick(now);
        }
        fn input_is_empty(&self) -> bool {
            self.inner.input_is_empty()
        }
        fn clear_input(&mut self) {
            self.inner.clear_input();
        }
        fn set_input(&mut self, text: &str) {
            self.inner.set_input(text);
        }
        fn set_ui_operation(&mut self, operation: Option<UiOperation>) {
            self.inner.set_ui_operation(operation);
        }
        fn set_session_replace_pending(&mut self, pending: bool) {
            self.inner.set_session_replace_pending(pending);
        }
        fn set_session_picker(&mut self, entries: Option<&[SessionPickerEntry]>) {
            self.inner.set_session_picker(entries);
        }
        fn toast(&mut self, text: &str, duration: Duration) {
            self.toasts.push(text.to_string());
            self.inner.toast(text, duration);
        }
        fn set_model_overlay(&mut self, overlay: Option<ModelOverlay>) -> bool {
            self.overlay = overlay;
            self.hosted
        }
        fn hosts_extension_overlays(&self) -> bool {
            self.hosted
        }
    }

    fn fallback_catalog(current: &str) -> ModelCatalogLoad {
        ModelCatalogLoad {
            entries: vec![ModelCatalogEntry {
                id: current.to_string(),
                name: current.to_string(),
                context_window: None,
                max_completion_tokens: None,
            }],
            warnings: Vec::new(),
        }
    }

    fn write_home_config(home: &Path, contents: &str) -> PathBuf {
        let path = crate::config::config_path(home);
        std::fs::create_dir_all(path.parent().expect("config dir")).expect("mkdir");
        std::fs::write(&path, contents).expect("write config");
        path
    }

    fn sample_status(model: &str) -> StatusSnapshot {
        StatusSnapshot {
            model: model.to_string(),
            used_tokens: None,
            context_window: 256_000,
            auto_compact_threshold_percent: 85,
            base_url: "https://api.example.com/v1".into(),
        }
    }

    #[test]
    fn model_catalog_reload_sees_new_toml_without_restart() {
        let home = tempfile::tempdir().unwrap();
        let path = write_home_config(
            home.path(),
            r#"
model = "grok-4"
"#,
        );
        let mut catalog = load_model_catalog(&path, "grok-4").unwrap();
        assert_eq!(catalog.entries.len(), 1);
        assert_eq!(catalog.entries[0].id, "grok-4");

        std::fs::write(
            &path,
            r#"
[[models]]
id = "grok-4"
name = "Grok 4"

[[models]]
id = "grok-3"
name = "Grok 3"
"#,
        )
        .unwrap();
        let mut view = ModelProbe::hosted();
        reload_model_catalog(Some(path.as_path()), "grok-4", &mut catalog, &mut view);
        assert_eq!(
            catalog
                .entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["grok-4", "grok-3"]
        );
        assert!(
            view.toasts.is_empty(),
            "successful reload without duplicates must not toast: {:?}",
            view.toasts
        );
    }

    #[tokio::test]
    async fn model_unknown_id_toasts_unknown_model() {
        let (handle, _cmd_rx) = dummy_session_handle();
        let mut catalog = fallback_catalog("grok-4");
        let mut status = sample_status("grok-4");
        let mut view = ModelProbe::hosted();
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            Some("nope".into()),
            &queue,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(view.toasts, vec!["unknown model".to_string()]);
        assert_eq!(status.model, "grok-4");
        assert!(view.model.is_none());
    }

    #[tokio::test]
    async fn model_busy_toasts_busy() {
        let (handle, _cmd_rx) = dummy_session_handle();
        let mut catalog = ModelCatalogLoad {
            entries: vec![
                ModelCatalogEntry {
                    id: "grok-4".into(),
                    name: "grok-4".into(),
                    context_window: None,
                    max_completion_tokens: None,
                },
                ModelCatalogEntry {
                    id: "grok-3".into(),
                    name: "grok-3".into(),
                    context_window: None,
                    max_completion_tokens: None,
                },
            ],
            warnings: Vec::new(),
        };
        let mut status = sample_status("grok-4");
        let mut view = ModelProbe::hosted();
        let queue = PromptQueueView {
            running_prompt_id: Some("turn-1".into()),
            queued: vec![],
        };
        handle_model_command(
            &handle,
            Some("grok-3".into()),
            &queue,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(view.toasts, vec!["busy".to_string()]);
        assert_eq!(status.model, "grok-4");
        assert!(view.model.is_none());
    }

    #[test]
    fn model_missing_catalog_is_current_only_no_toast() {
        let home = tempfile::tempdir().unwrap();
        let path = crate::config::config_path(home.path());
        let mut catalog = fallback_catalog("grok-4");
        let mut view = ModelProbe::hosted();
        reload_model_catalog(Some(path.as_path()), "grok-4", &mut catalog, &mut view);
        assert_eq!(catalog.entries.len(), 1);
        assert_eq!(catalog.entries[0].id, "grok-4");
        assert!(view.toasts.is_empty(), "{:?}", view.toasts);
    }

    #[test]
    fn model_bad_toml_keeps_last_catalog_and_toasts() {
        let home = tempfile::tempdir().unwrap();
        let path = write_home_config(
            home.path(),
            r#"
[[models]]
id = "grok-4"
[[models]]
id = "grok-3"
"#,
        );
        let mut catalog = load_model_catalog(&path, "grok-4").unwrap();
        assert_eq!(catalog.entries.len(), 2);
        std::fs::write(&path, "[[[ not toml").unwrap();
        let mut view = ModelProbe::hosted();
        reload_model_catalog(Some(path.as_path()), "grok-4", &mut catalog, &mut view);
        assert_eq!(
            catalog.entries.len(),
            2,
            "bad toml must keep last good catalog"
        );
        assert_eq!(view.toasts, vec!["config.toml: invalid TOML".to_string()]);
    }

    #[test]
    fn model_duplicate_warning_toasts_once() {
        let home = tempfile::tempdir().unwrap();
        let path = write_home_config(
            home.path(),
            r#"
[[models]]
id = "grok-4"
[[models]]
id = "grok-4"
name = "Grok 4 last"
"#,
        );
        let mut catalog = fallback_catalog("grok-4");
        let mut view = ModelProbe::hosted();
        reload_model_catalog(Some(path.as_path()), "grok-4", &mut catalog, &mut view);
        assert_eq!(catalog.entries.len(), 1);
        assert_eq!(catalog.entries[0].name, "Grok 4 last");
        assert_eq!(view.toasts, vec!["duplicate model id: grok-4".to_string()]);
    }

    #[tokio::test]
    async fn model_switch_updates_status_snapshot_and_footer() {
        let (handle, mut cmd_rx) = dummy_session_handle();
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if let SessionCommand::SetModel {
                    model,
                    context_window,
                    max_completion_tokens,
                    respond_to,
                } = cmd
                {
                    assert_eq!(model, "grok-3");
                    assert_eq!(context_window, Some(128_000));
                    assert_eq!(max_completion_tokens, Some(4096));
                    let _ = respond_to.send(Ok(()));
                }
            }
        });
        let mut catalog = ModelCatalogLoad {
            entries: vec![
                ModelCatalogEntry {
                    id: "grok-4".into(),
                    name: "Grok 4".into(),
                    context_window: Some(256_000),
                    max_completion_tokens: Some(8192),
                },
                ModelCatalogEntry {
                    id: "grok-3".into(),
                    name: "Grok 3".into(),
                    context_window: Some(128_000),
                    max_completion_tokens: Some(4096),
                },
            ],
            warnings: Vec::new(),
        };
        let mut status = sample_status("grok-4");
        let mut view = ModelProbe::hosted();
        view.overlay = Some(model_overlay_from(&catalog, "grok-4"));
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            Some("grok-3".into()),
            &queue,
            &None,
            &None,
            &None,
            None,
            &mut catalog,
            &mut status,
            &mut view,
        )
        .await;
        assert_eq!(status.model, "grok-3");
        assert_eq!(status.context_window, 128_000);
        assert_eq!(view.model.as_deref(), Some("grok-3"));
        assert_eq!(view.context_window, Some(128_000));
        assert!(view.overlay.is_none(), "successful switch closes the card");
        assert!(view.toasts.is_empty(), "{:?}", view.toasts);
    }

    #[tokio::test]
    async fn null_view_model_lists_catalog() {
        let home = tempfile::tempdir().unwrap();
        let path = write_home_config(
            home.path(),
            r#"
[[models]]
id = "grok-4"
[[models]]
id = "grok-3"
"#,
        );
        let (handle, _cmd_rx) = dummy_session_handle();
        let mut catalog = fallback_catalog("grok-4");
        let mut status = sample_status("grok-4");
        let mut view = ModelProbe::null();
        let queue = PromptQueueView::default();
        handle_model_command(
            &handle,
            None,
            &queue,
            &None,
            &None,
            &None,
            Some(path.as_path()),
            &mut catalog,
            &mut status,
            &mut view,
        )
        .await;
        assert!(
            view.systems.iter().any(|line| line.contains("› grok-4")),
            "{:?}",
            view.systems
        );
        assert!(
            view.systems.iter().any(|line| line.contains("grok-3")),
            "{:?}",
            view.systems
        );
        assert!(view.toasts.is_empty(), "{:?}", view.toasts);
    }

    #[test]
    fn rename_overlay_prefills_picker_title_or_first_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"schema_version":2}"#,
                "\n",
                r#"{"type":"system","content":"sys"}"#,
                "\n",
                r#"{"type":"user","content":"hello"}"#,
                "\n",
                r#"{"type":"session_meta","title":"Renamed","manual":true}"#,
                "\n",
            ),
        )
        .unwrap();
        let overlay = rename_overlay_from(&path, &[]);
        assert_eq!(overlay.buffer, "Renamed");
        assert_eq!(overlay.cursor, "Renamed".len());

        let missing = dir.path().join("missing.jsonl");
        let overlay =
            rename_overlay_from(&missing, &[ConversationItem::user("first user in memory")]);
        assert_eq!(overlay.buffer, "first user in memory");
        assert_eq!(overlay.cursor, "first user in memory".len());

        let env = ConversationItem::user(format!(
            "{}\n<cwd>/repo</cwd>\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let overlay = rename_overlay_from(
            &missing,
            &[
                ConversationItem::system("sys"),
                env,
                ConversationItem::user("real prompt"),
            ],
        );
        assert_eq!(overlay.buffer, "real prompt");
        assert_eq!(overlay.cursor, "real prompt".len());
    }

    #[test]
    fn status_overlay_formats_used_tokens_and_always_approve() {
        let overlay = status_overlay_from(
            "grok-4",
            true,
            false,
            Some(12_000),
            256_000,
            85,
            "sess-uuid",
            Path::new("/tmp/work"),
            None,
            "not a url https://user:secret@api.example.com/v1",
        );
        assert_eq!(overlay.lines[1].1, "always-approve");
        assert_eq!(overlay.lines[2].1, "12K / 256K (compact 85%)");
        assert_eq!(overlay.lines[5].1, "not a url https://api.example.com/v1");
        let blob = overlay
            .lines
            .iter()
            .map(|(_, value)| value.as_str())
            .collect::<String>();
        assert!(!blob.contains("secret"), "{blob}");
    }

    #[test]
    fn begin_next_turn_clock_only_when_prompts_are_queued() {
        let stale = PromptQueueView {
            running_prompt_id: Some("ended".into()),
            queued: vec![],
        };
        assert!(!should_begin_turn_after_ended(&stale));
        assert!(stale.busy());

        let queued = PromptQueueView {
            running_prompt_id: Some("ended".into()),
            queued: vec![QueuedPromptView {
                prompt_id: "next".into(),
                preview: "next".into(),
                text: "next".into(),
                kind: QueuedKind::Prompt,
            }],
        };
        assert!(should_begin_turn_after_ended(&queued));
    }

    #[test]
    fn reject_compact_message_matches_actor() {
        assert_eq!(reject_compact_message(true), "compact is already running");
        assert_eq!(
            reject_compact_message(false),
            "a turn or queued prompt is already pending"
        );
    }

    #[test]
    fn session_busy_includes_in_flight_compact() {
        let queue = PromptQueueView::default();
        let idle_compact: Option<oneshot::Receiver<Result<bool, String>>> = None;
        let idle_rewind: Option<oneshot::Receiver<RewindReport>> = None;
        assert!(!session_busy(&queue, &idle_compact, &idle_rewind));

        let (_tx, rx) = oneshot::channel();
        assert!(session_busy(&queue, &Some(rx), &idle_rewind));
    }

    #[test]
    fn rewind_picks_skip_environment_context() {
        let env = ConversationItem::user(format!(
            "{}\n<cwd>/repo</cwd>\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let items = vec![
            ConversationItem::system("sys"),
            env,
            ConversationItem::indexed_user("first turn", 1),
            ConversationItem::indexed_user("second turn", 2),
        ];
        assert_eq!(
            rewind_picks_from_items(&items),
            vec![
                RewindPick {
                    prompt_index: 1,
                    preview: "first turn".into(),
                },
                RewindPick {
                    prompt_index: 2,
                    preview: "second turn".into(),
                },
            ]
        );
    }

    #[test]
    fn rewind_picks_skip_session_meta() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("first turn", 1),
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("Fix picker wrap".into()),
                manual: true,
            }),
            ConversationItem::indexed_user("second turn", 2),
        ];
        assert_eq!(
            rewind_picks_from_items(&items),
            vec![
                RewindPick {
                    prompt_index: 1,
                    preview: "first turn".into(),
                },
                RewindPick {
                    prompt_index: 2,
                    preview: "second turn".into(),
                },
            ]
        );
    }

    #[test]
    fn rewind_picks_use_indexed_user_previews_and_skip_unindexed() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("ignored"),
            ConversationItem::indexed_user("first turn", 1),
            ConversationItem::indexed_user("  \nlatest turn\nmore", 2),
        ];
        assert_eq!(
            rewind_picks_from_items(&items),
            vec![
                RewindPick {
                    prompt_index: 1,
                    preview: "first turn".into(),
                },
                RewindPick {
                    prompt_index: 2,
                    preview: "latest turn".into(),
                },
            ]
        );
        assert_eq!(rewind_preview(""), "(no preview)");
        assert_eq!(rewind_preview("   \n  "), "(no preview)");
        let long = "x".repeat(80);
        let preview = rewind_preview(&long);
        assert!(preview.ends_with('\u{2026}'));
        assert_eq!(preview.chars().count(), 60);
    }

    #[test]
    fn session_busy_includes_in_flight_rewind() {
        let queue = PromptQueueView::default();
        let idle_compact: Option<oneshot::Receiver<Result<bool, String>>> = None;
        let (_tx, rx) = oneshot::channel::<RewindReport>();
        assert!(session_busy(&queue, &idle_compact, &Some(rx)));
    }

    fn unused_sampler_config() -> SamplerConfig {
        SamplerConfig {
            base_url: "https://example.invalid/v1".into(),
            api_key: Some("k".into()),
            model: "grok-4".into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            query_params: Vec::new(),
            context_window: 256_000,
            context_window_overridden: true,
            max_completion_tokens: 8_192,
            max_completion_tokens_overridden: true,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: true,
            provider_scope: derive_provider_scope(
                ApiBackend::ChatCompletions,
                None,
                "grok-4",
                "https://example.invalid/v1",
            )
            .unwrap(),
        }
    }

    fn write_resume_jsonl(path: &Path) {
        std::fs::write(path, "{\"type\":\"system\",\"content\":\"sys\"}\n").unwrap();
    }

    fn empty_config_wiring(cwd: &Path) -> SessionWiring {
        let cfg = load_config(
            &Cli::try_parse_from(["nanobuild"]).unwrap(),
            &EnvSnapshot {
                api_key: Some("test-key".into()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let policy = session_policy_from_app_config(&cfg, cwd).unwrap();
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "caller-scope",
            "grok-4",
        ))
        .with_policy(policy)
    }

    fn assert_empty_config_policy(handle: &SessionHandle) {
        let policy = handle.policy();
        let cwd = handle.cwd();
        assert!(policy.enforce_workspace_boundary);
        assert!(policy.bash_verdict().is_none());
        assert!(policy
            .policy
            .evaluate(&ToolAccess::Bash("echo hi".into()), &cwd)
            .is_none());
        assert!(matches!(
            policy
                .policy
                .evaluate(&ToolAccess::Read(Some(cwd.join(".env"))), &cwd),
            Some(PolicyVerdict::Deny(_))
        ));
    }

    #[tokio::test]
    async fn replace_session_keeps_empty_config_policy() {
        let dir = tempfile::tempdir().unwrap();
        let resume = dir.path().join("session.jsonl");
        write_resume_jsonl(&resume);
        let wiring = empty_config_wiring(dir.path());
        let (permission, mut asks_rx) = InteractivePermission::pair();
        let mut handle = AgentHost::new_session_with_max_turns(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            unused_sampler_config(),
            permission.clone(),
            Some(resume),
            None,
            wiring.clone(),
        )
        .await
        .unwrap();
        let mut events = handle.subscribe().unwrap();
        assert_empty_config_policy(&handle);

        let next_resume = dir.path().join("cleared.jsonl");
        write_resume_jsonl(&next_resume);
        let factory = host_session_factory(
            handle.cwd(),
            AgentDefinition::builtin(),
            unused_sampler_config(),
            permission.clone(),
            None,
            wiring.clone(),
        );
        let prepared = factory(Some(next_resume))
            .await
            .expect("prepare replacement");
        let mut queue = PromptQueueView::default();
        let mut active_ask = None;
        let mut cancel_ack = None;
        let mut compact_rx = None;
        let mut rewind_rx = None;
        let mut mcp_rx = None;
        let mut mcp_cache = handle.mcp_status();
        let mut skills_rx = None;
        let mut skill_toggle_rx = None;
        let mut skills_cache = handle.skills_status();
        let mut overlays = McpsSkillsUi::default();
        let mut delete_rx = None;
        let mut pending_line = None;
        let mut pending_rewind = None;
        let mut after_cancel = AfterCancel::None;
        let mut view = NullView::default();
        install_prepared_session(
            &mut handle,
            &mut events,
            &mut asks_rx,
            &mut queue,
            &mut active_ask,
            &mut cancel_ack,
            &mut compact_rx,
            &mut rewind_rx,
            &mut mcp_rx,
            &mut mcp_cache,
            &mut skills_rx,
            &mut skill_toggle_rx,
            &mut skills_cache,
            &mut overlays,
            &mut delete_rx,
            &mut pending_line,
            &mut pending_rewind,
            &mut after_cancel,
            &mut view,
            prepared,
            None,
        );
        assert_empty_config_policy(&handle);
        handle.send(SessionCommand::Shutdown);
    }

    #[tokio::test]
    async fn run_session_ui_with_input_threads_empty_config_wiring_through_clear() {
        let dir = tempfile::tempdir().unwrap();
        let resume = dir.path().join("session.jsonl");
        write_resume_jsonl(&resume);
        let wiring = empty_config_wiring(dir.path());
        let (permission, asks_rx) = InteractivePermission::pair();
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        input_tx.send(InputEvent::Line("/clear".into())).unwrap();
        let ui = tokio::spawn(run_session_ui_with_input(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            unused_sampler_config(),
            permission,
            asks_rx,
            Some(resume),
            None,
            Some(input_rx),
            wiring,
        ));
        let code = exit_ui_after_session_replace(input_tx, ui).await;
        assert_eq!(code, 0);
    }
}
