use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use nanobuild_agent::AgentDefinition;
use nanobuild_sampler::SamplerConfig;
use nanobuild_shell::{
    AgentHost, HostError, RewindReport, SessionCommand, SessionEvent, SessionEventReceiver,
    SessionHandle, SessionWiring,
};
use nanobuild_tools::PermissionDecision;
use nanobuild_types::ConversationItem;
use tokio::sync::{mpsc, oneshot};

use crate::extensions_ui::{format_mcp_status, format_skills_status};
use crate::input::{parse_input, split_continuation, ParsedInput, SlashCommand};
use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::tui::{git_branch, slash_commands, NullView, SessionView, SystemKind, TuiView};
use nanobuild_skills::SkillInfo;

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
    CtrlC,
    Eof,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPickerEntry {
    pub path: PathBuf,
    pub title: String,
    pub detail: String,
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
            ConversationItem::User(user) => Some(RewindPick {
                prompt_index: user.prompt_index?,
                preview: rewind_preview(&user.content),
            }),
            _ => None,
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptQueueView {
    pub running_prompt_id: Option<String>,
    pub queued_count: usize,
}

impl PromptQueueView {
    pub fn apply(&mut self, event: &SessionEvent) {
        if let SessionEvent::PromptQueueState {
            running_prompt_id,
            queued_count,
        } = event
        {
            self.running_prompt_id = running_prompt_id.clone();
            self.queued_count = *queued_count;
        }
    }

    pub fn busy(&self) -> bool {
        self.running_prompt_id.is_some() || self.queued_count > 0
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
    view: &mut dyn SessionView,
) {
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
    mcp_cache: &mut Vec<nanobuild_mcp::McpServerInfo>,
    skills_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skills_cache: &mut Vec<SkillInfo>,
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
    *skills_cache = handle.skills_status();
    *delete_rx = None;
    *pending_line = None;
    *pending_rewind = None;
    *after_cancel = AfterCancel::None;
    while asks_rx.try_recv().is_ok() {}
    apply_replaced_session_to_view(view, queue, &prepared.items);
    view.set_header(branch, &handle.cwd());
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
    queue.queued_count > 0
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
    _wiring: SessionWiring,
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
    let mut skills_cache = handle.skills_status();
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
    view.set_permission_mode(permission.bypass(), permission.accept_edits());
    view.set_queue(&queue);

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
                    if let SessionEvent::McpServersUpdated {
                        epoch,
                        servers,
                        ..
                    } = &event
                    {
                        if *epoch == handle.extension_snapshot().epoch {
                            mcp_cache = servers.clone();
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
                    Some(Ok(Ok(()))) => view.system("mcp reconnect completed", SystemKind::Info),
                    Some(Ok(Err(err))) => view.system(&err, SystemKind::Error),
                    Some(Err(_)) | None => view.system("mcp reconnect failed", SystemKind::Error),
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
                match skills {
                    Some(Ok(Ok(()))) => {
                        view.system("skills reloaded", SystemKind::Info);
                        for line in format_skills_status(
                            &skills_cache,
                            &handle.skills_diagnostics(),
                        ) {
                            view.system(&line, SystemKind::Info);
                        }
                    }
                    Some(Ok(Err(err))) => view.system(&err, SystemKind::Error),
                    Some(Err(_)) | None => view.system("skills reload failed", SystemKind::Error),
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
                            &mut skills_cache,
                            &mut delete_rx,
                            &mut pending_line,
                            &mut pending_rewind,
                            &mut after_cancel,
                            view,
                            prepared,
                            branch.as_deref(),
                        );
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
                        &skills_cache,
                        &mut delete_rx,
                        &mut delete_overlay_open,
                        &mut pending_rewind,
                        &mut after_cancel,
                        &mut pending_line,
                        &mut replace_phase,
                        &factory,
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
                            &skills_cache,
                            &mut delete_rx,
                            &mut delete_overlay_open,
                            &mut pending_rewind,
                            &mut after_cancel,
                            &mut pending_line,
                            &mut replace_phase,
                            &factory,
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
        .is_some_and(|items| nanobuild_chat::conversation_is_unused(&items))
}

async fn wait_cancel_ack(handle: &SessionHandle) {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel { respond_to: tx });
    let _ = rx.await;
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
    let paths = nanobuild_chat::list_session_paths(dir).map_err(|err| err.to_string())?;
    let now = std::time::SystemTime::now();
    Ok(paths
        .into_iter()
        .filter(|path| path != current)
        .filter_map(|path| {
            let title = nanobuild_chat::first_user_preview(&path)?;
            let modified = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .unwrap_or(now);
            Some(SessionPickerEntry {
                path,
                title,
                detail: nanobuild_chat::format_time_ago(modified, now),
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
        handle.send(SessionCommand::Cancel { respond_to: tx });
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

fn skill_is_user_invocable(skills: &[SkillInfo], name: &str) -> bool {
    skills
        .iter()
        .any(|skill| skill.name == name && skill.enabled && skill.user_invocable)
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
    mcp_cache: &[nanobuild_mcp::McpServerInfo],
    skills_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skills_cache: &[SkillInfo],
    delete_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    delete_overlay_open: &mut bool,
    pending_rewind: &mut Option<PendingRewind>,
    after_cancel: &mut AfterCancel,
    pending_line: &mut Option<String>,
    replace_phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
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
                delete_overlay_open,
                pending_rewind,
                after_cancel,
                pending_line,
                replace_phase,
                factory,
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
            match nanobuild_chat::remove_session_artifacts(&path).await {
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
                view,
            );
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
        handle.send(SessionCommand::Cancel { respond_to: tx });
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
    mcp_cache: &[nanobuild_mcp::McpServerInfo],
    skills_rx: &mut Option<oneshot::Receiver<Result<(), String>>>,
    skills_cache: &[SkillInfo],
    delete_overlay_open: &mut bool,
    pending_rewind: &mut Option<PendingRewind>,
    after_cancel: &mut AfterCancel,
    pending_line: &mut Option<String>,
    replace_phase: &mut Option<SessionReplacePhase>,
    factory: &SessionFactory,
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
            for line in format_mcp_status(mcp_cache) {
                view.system(&line, SystemKind::Info);
            }
        }
        ParsedInput::Slash(SlashCommand::McpReconnect(server)) => {
            if session_busy(queue, compact_rx, rewind_rx)
                || handle.extension_snapshot().in_flight.is_some()
            {
                view.system("busy", SystemKind::Error);
                return None;
            }
            let submitted = handle.submit_mcp_reconnect(server.clone());
            *mcp_rx = Some(submitted.completion);
            view.system(&format!("reconnecting {server}"), SystemKind::Info);
        }
        ParsedInput::Slash(SlashCommand::SkillsList) => {
            for line in format_skills_status(skills_cache, &handle.skills_diagnostics()) {
                view.system(&line, SystemKind::Info);
            }
        }
        ParsedInput::Slash(SlashCommand::SkillsReload) => {
            if session_busy(queue, compact_rx, rewind_rx)
                || handle.extension_snapshot().in_flight.is_some()
            {
                view.system("busy", SystemKind::Error);
                return None;
            }
            let submitted = handle.submit_skills_reload();
            *skills_rx = Some(submitted.completion);
            view.system("reloading skills", SystemKind::Info);
        }
        ParsedInput::Slash(SlashCommand::SkillInvoke { name, args }) => {
            if rewind_rx.is_some() {
                view.system(reject_rewind_message(true), SystemKind::Error);
                return None;
            }
            submit_skill_turn(handle, queue, view, name, args, text);
        }
        ParsedInput::Slash(SlashCommand::InvalidUsage { command, usage }) => {
            view.system(
                &format!("invalid usage for {command}; usage: {usage}"),
                SystemKind::Error,
            );
        }
        ParsedInput::Slash(SlashCommand::Unknown(cmd)) => {
            if let Some((name, args)) = unknown_skill_parts(&cmd) {
                if skill_is_user_invocable(skills_cache, &name) {
                    if rewind_rx.is_some() {
                        view.system(reject_rewind_message(true), SystemKind::Error);
                        return None;
                    }
                    submit_skill_turn(handle, queue, view, name, args, text);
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
    use nanobuild_sampler::derive_provider_scope;
    use nanobuild_tools::{PolicyVerdict, ToolAccess};
    use nanobuild_types::ProviderScope;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::timeout;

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
    fn begin_next_turn_clock_only_when_prompts_are_queued() {
        let stale = PromptQueueView {
            running_prompt_id: Some("ended".into()),
            queued_count: 0,
        };
        assert!(!should_begin_turn_after_ended(&stale));
        assert!(stale.busy());

        let queued = PromptQueueView {
            running_prompt_id: Some("ended".into()),
            queued_count: 1,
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
        let mut skills_cache = handle.skills_status();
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
            &mut skills_cache,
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
