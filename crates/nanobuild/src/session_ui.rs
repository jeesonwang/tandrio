use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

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

use crate::input::{parse_input, split_continuation, ParsedInput, SlashCommand};
use crate::permission_ui::{InteractivePermission, PermissionAsk};
use crate::tui::{git_branch, slash_commands, NullView, SessionView, SystemKind, TuiView};

trait TerminalEvents {
    fn handle_terminal(&mut self, event: crossterm::event::Event) -> Option<InputEvent> {
        let _ = event;
        None
    }
}

impl TerminalEvents for NullView {}

impl TerminalEvents for TuiView {
    fn handle_terminal(&mut self, event: crossterm::event::Event) -> Option<InputEvent> {
        let out = self.handle_crossterm(event);
        let _ = self.draw();
        out
    }
}

pub enum InputEvent {
    Line(String),
    CtrlC,
    Eof,
    Error(String),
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
#[allow(dead_code)]
pub enum UiOperation {
    LoadingSession,
    ClearingSession,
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
    target: Option<u64>,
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
            definition,
            sampler,
            max_turns,
            wiring,
            branch,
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
            definition,
            sampler,
            max_turns,
            wiring,
            branch,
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
    let branch = git_branch(&handle.cwd());
    let mut view = NullView::default();
    run_session_loop_with_max_turns(
        handle,
        events,
        permission,
        asks_rx,
        Some(input_rx),
        None,
        first_prompt,
        definition,
        sampler,
        None,
        wiring,
        branch,
        &mut view,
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
    definition: AgentDefinition,
    sampler: SamplerConfig,
    max_turns: Option<u32>,
    wiring: SessionWiring,
    branch: Option<String>,
    view: &mut V,
) -> i32 {
    let mut queue = PromptQueueView::default();
    let mut active_ask: Option<PermissionAsk> = None;
    let mut cancel_ack: Option<oneshot::Receiver<()>> = None;
    let mut compact_rx: Option<oneshot::Receiver<Result<bool, String>>> = None;
    let mut rewind_rx: Option<oneshot::Receiver<RewindReport>> = None;
    let mut pending_rewind: Option<PendingRewind> = None;
    let mut after_cancel = AfterCancel::None;
    let mut pending_line: Option<String> = None;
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
                view.set_permission_ask(Some((&ask.name, &ask.summary)));
                active_ask = Some(ask);
            },
            event = events.recv() => match event {
                Some(event) => {
                    view.apply_event(&event);
                    if matches!(event, SessionEvent::PromptQueueState { .. }) {
                        queue.apply(&event);
                        view.set_queue(&queue);
                    }
                    if let SessionEvent::TurnEnded { .. } = &event {
                        cancel_ack = None;
                        if should_begin_turn_after_ended(&queue) {
                            view.begin_turn();
                        }
                        if let Some(code) = apply_after_cancel(
                            &mut after_cancel,
                            &mut handle,
                            &mut events,
                            &permission,
                            &mut asks_rx,
                            &mut queue,
                            &mut active_ask,
                            &mut cancel_ack,
                            &mut compact_rx,
                            &mut rewind_rx,
                            &mut pending_line,
                            &definition,
                            &sampler,
                            max_turns,
                            &wiring,
                            view,
                        )
                        .await
                        {
                            return code;
                        }
                    }
                }
                None => {
                    view.system("session actor exited unexpectedly", SystemKind::Error);
                    return 1;
                }
            },
            _ack = async {
                match cancel_ack.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => None,
                }
            }, if cancel_ack.is_some() => {
                cancel_ack = None;
                if let Some(code) = apply_after_cancel(
                    &mut after_cancel,
                    &mut handle,
                    &mut events,
                    &permission,
                    &mut asks_rx,
                    &mut queue,
                    &mut active_ask,
                    &mut cancel_ack,
                    &mut compact_rx,
                    &mut rewind_rx,
                    &mut pending_line,
                    &definition,
                    &sampler,
                    max_turns,
                    &wiring,
                    view,
                )
                .await
                {
                    return code;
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
                    Some(Ok(Ok(true))) => view.system("compacted", SystemKind::Info),
                    Some(Ok(Ok(false))) => view.system("nothing to compact", SystemKind::Info),
                    Some(Ok(Err(err))) => view.system(&err, SystemKind::Error),
                    Some(Err(_)) | None => view.system("compact failed", SystemKind::Error),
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
                        }
                        show_rewind_report(view, &report);
                    }
                    Some(Err(_)) | None => view.system("rewind failed", SystemKind::Error),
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
                        &mut events,
                        &permission,
                        &mut asks_rx,
                        &mut queue,
                        &mut active_ask,
                        &mut cancel_ack,
                        &mut compact_rx,
                        &mut rewind_rx,
                        &mut pending_rewind,
                        &mut after_cancel,
                        &mut pending_line,
                        &definition,
                        &sampler,
                        max_turns,
                        &wiring,
                        view,
                    )
                    .await
                    {
                        return code;
                    }
                }
                None => {
                    handle_exit(&handle, session_busy(&queue, &compact_rx, &rewind_rx)).await;
                    return 0;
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
                            &mut events,
                            &permission,
                            &mut asks_rx,
                            &mut queue,
                            &mut active_ask,
                            &mut cancel_ack,
                            &mut compact_rx,
                            &mut rewind_rx,
                            &mut pending_rewind,
                            &mut after_cancel,
                            &mut pending_line,
                            &definition,
                            &sampler,
                            max_turns,
                            &wiring,
                            view,
                        )
                        .await
                        {
                            return code;
                        }
                    }
                }
                None => {
                    handle_exit(&handle, session_busy(&queue, &compact_rx, &rewind_rx)).await;
                    return 0;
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
    let events = new_handle.subscribe().map_err(|err| format!("{err:?}"))?;
    handle.send(SessionCommand::Shutdown);
    Ok((new_handle, events))
}

pub async fn handle_exit(handle: &SessionHandle, turn_running: bool) {
    if turn_running {
        wait_cancel_ack(handle).await;
    }
    handle.send(SessionCommand::Shutdown);
}

async fn wait_cancel_ack(handle: &SessionHandle) {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel { respond_to: tx });
    let _ = rx.await;
}

fn show_help(view: &mut dyn SessionView, session_id: &str) {
    view.system(&format!("session {session_id}"), SystemKind::Info);
    for entry in slash_commands() {
        view.system(
            &format!("  {:<16} {}", entry.command, entry.help),
            SystemKind::Info,
        );
    }
}

fn show_rewind_report(view: &mut dyn SessionView, report: &RewindReport) {
    if !report.message.is_empty() {
        view.system(&report.message, SystemKind::Info);
    }
    if let Some(target) = report.target {
        view.system(&format!("rewind target: {target}"), SystemKind::Info);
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

pub fn resolve_slash_resume(current: &Path, id: &str) -> Result<PathBuf, String> {
    let dir = current
        .parent()
        .ok_or_else(|| "no session directory".to_string())?;
    crate::cli::resolve_session_id(dir, id)
}

fn show_session_list(view: &mut dyn SessionView, current: &Path) {
    let Some(dir) = current.parent() else {
        view.system("no session directory", SystemKind::Error);
        return;
    };
    let paths = match nanobuild_chat::list_session_paths(dir) {
        Ok(paths) => paths,
        Err(err) => {
            view.system(&err.to_string(), SystemKind::Error);
            return;
        }
    };
    if paths.is_empty() {
        view.system("no session to resume", SystemKind::Info);
        return;
    }
    view.system("sessions:", SystemKind::Info);
    for path in &paths {
        let id = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("?");
        if path == current {
            view.system(&format!("  {id}  (current)"), SystemKind::Info);
        } else {
            view.system(&format!("  {id}"), SystemKind::Info);
        }
    }
    view.system("usage: /resume <id>", SystemKind::Info);
}

#[derive(Clone, Default)]
enum AfterCancel {
    #[default]
    None,
    Clear,
    Exit,
    Resume(PathBuf),
}

fn request_cancel(handle: &SessionHandle, cancel_ack: &mut Option<oneshot::Receiver<()>>) {
    if cancel_ack.is_none() {
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Cancel { respond_to: tx });
        *cancel_ack = Some(rx);
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_after_cancel(
    after_cancel: &mut AfterCancel,
    handle: &mut SessionHandle,
    events: &mut SessionEventReceiver,
    permission: &Arc<InteractivePermission>,
    asks_rx: &mut mpsc::UnboundedReceiver<PermissionAsk>,
    queue: &mut PromptQueueView,
    active_ask: &mut Option<PermissionAsk>,
    cancel_ack: &mut Option<oneshot::Receiver<()>>,
    compact_rx: &mut Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &mut Option<oneshot::Receiver<RewindReport>>,
    pending_line: &mut Option<String>,
    definition: &AgentDefinition,
    sampler: &SamplerConfig,
    max_turns: Option<u32>,
    wiring: &SessionWiring,
    view: &mut dyn SessionView,
) -> Option<i32> {
    match std::mem::take(after_cancel) {
        AfterCancel::None => None,
        AfterCancel::Exit => {
            handle_exit(handle, false).await;
            Some(0)
        }
        AfterCancel::Clear => {
            replace_session(
                handle,
                events,
                permission,
                asks_rx,
                queue,
                active_ask,
                cancel_ack,
                compact_rx,
                rewind_rx,
                pending_line,
                definition,
                sampler,
                None,
                max_turns,
                wiring,
                view,
            )
            .await;
            None
        }
        AfterCancel::Resume(path) => {
            replace_session(
                handle,
                events,
                permission,
                asks_rx,
                queue,
                active_ask,
                cancel_ack,
                compact_rx,
                rewind_rx,
                pending_line,
                definition,
                sampler,
                Some(path),
                max_turns,
                wiring,
                view,
            )
            .await;
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn replace_session(
    handle: &mut SessionHandle,
    events: &mut SessionEventReceiver,
    permission: &Arc<InteractivePermission>,
    asks_rx: &mut mpsc::UnboundedReceiver<PermissionAsk>,
    queue: &mut PromptQueueView,
    active_ask: &mut Option<PermissionAsk>,
    cancel_ack: &mut Option<oneshot::Receiver<()>>,
    compact_rx: &mut Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &mut Option<oneshot::Receiver<RewindReport>>,
    pending_line: &mut Option<String>,
    definition: &AgentDefinition,
    sampler: &SamplerConfig,
    resume_path: Option<PathBuf>,
    max_turns: Option<u32>,
    wiring: &SessionWiring,
    view: &mut dyn SessionView,
) {
    let next_cwd = handle.cwd();
    let next_definition = definition.clone();
    let next_sampler = sampler.clone();
    let next_permission = permission.clone();
    let next_wiring = wiring.clone();
    match handle_clear(handle, false, move || {
        AgentHost::new_session_with_max_turns(
            next_cwd,
            next_definition,
            next_sampler,
            next_permission,
            resume_path,
            max_turns,
            next_wiring,
        )
    })
    .await
    {
        Ok((new_handle, new_events)) => {
            *handle = new_handle;
            *events = new_events;
            *queue = PromptQueueView::default();
            *active_ask = None;
            *cancel_ack = None;
            *compact_rx = None;
            *rewind_rx = None;
            *pending_line = None;
            while asks_rx.try_recv().is_ok() {}
            apply_replaced_session_to_view(view, queue, &handle.items().await.unwrap_or_default());
            // cwd is unchanged; do not spawn git while the TUI is in raw/alt-screen.
        }
        Err(err) => view.system(&err, SystemKind::Error),
    }
}

fn apply_replaced_session_to_view(
    view: &mut dyn SessionView,
    queue: &PromptQueueView,
    items: &[ConversationItem],
) {
    view.set_queue(queue);
    view.set_permission_ask(None);
    view.replace_items(items);
    view.reset_usage();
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

#[allow(clippy::too_many_arguments)]
async fn dispatch_input(
    input: InputEvent,
    handle: &mut SessionHandle,
    events: &mut SessionEventReceiver,
    permission: &Arc<InteractivePermission>,
    asks_rx: &mut mpsc::UnboundedReceiver<PermissionAsk>,
    queue: &mut PromptQueueView,
    active_ask: &mut Option<PermissionAsk>,
    cancel_ack: &mut Option<oneshot::Receiver<()>>,
    compact_rx: &mut Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &mut Option<oneshot::Receiver<RewindReport>>,
    pending_rewind: &mut Option<PendingRewind>,
    after_cancel: &mut AfterCancel,
    pending_line: &mut Option<String>,
    definition: &AgentDefinition,
    sampler: &SamplerConfig,
    max_turns: Option<u32>,
    wiring: &SessionWiring,
    view: &mut dyn SessionView,
) -> Option<i32> {
    match input {
        InputEvent::Line(line) => {
            handle_line(
                line,
                handle,
                events,
                permission,
                asks_rx,
                queue,
                active_ask,
                cancel_ack,
                compact_rx,
                rewind_rx,
                pending_rewind,
                after_cancel,
                pending_line,
                definition,
                sampler,
                max_turns,
                wiring,
                view,
            )
            .await
        }
        InputEvent::CtrlC => {
            if pending_rewind.take().is_some() {
                view.set_confirmation(None);
                view.system("rewind cancelled", SystemKind::Info);
                return None;
            }
            let had_ask = active_ask.is_some();
            let busy = session_busy(queue, compact_rx, rewind_rx) || had_ask;
            if !busy && !view.input_is_empty() {
                view.clear_input();
            } else if let Some(code) = handle_ctrl_c(
                handle,
                active_ask,
                cancel_ack,
                session_busy(queue, compact_rx, rewind_rx),
            ) {
                return Some(code);
            } else {
                if had_ask {
                    view.permission_resolved(false);
                    view.set_permission_ask(None);
                }
                if had_ask || queue.busy() {
                    view.set_cancelling();
                }
            }
            None
        }
        InputEvent::Eof => {
            handle_exit(handle, session_busy(queue, compact_rx, rewind_rx)).await;
            Some(0)
        }
        InputEvent::Error(message) => {
            view.system(&message, SystemKind::Error);
            handle_exit(handle, session_busy(queue, compact_rx, rewind_rx)).await;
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
    events: &mut SessionEventReceiver,
    permission: &Arc<InteractivePermission>,
    asks_rx: &mut mpsc::UnboundedReceiver<PermissionAsk>,
    queue: &mut PromptQueueView,
    active_ask: &mut Option<PermissionAsk>,
    cancel_ack: &mut Option<oneshot::Receiver<()>>,
    compact_rx: &mut Option<oneshot::Receiver<Result<bool, String>>>,
    rewind_rx: &mut Option<oneshot::Receiver<RewindReport>>,
    pending_rewind: &mut Option<PendingRewind>,
    after_cancel: &mut AfterCancel,
    pending_line: &mut Option<String>,
    definition: &AgentDefinition,
    sampler: &SamplerConfig,
    max_turns: Option<u32>,
    wiring: &SessionWiring,
    view: &mut dyn SessionView,
) -> Option<i32> {
    if let Some(PendingRewind { target }) = *pending_rewind {
        match line.trim() {
            "y" | "Y" => {
                *pending_rewind = None;
                view.set_confirmation(None);
                start_rewind(handle, target, rewind_rx);
            }
            "n" | "N" => {
                *pending_rewind = None;
                view.set_confirmation(None);
                view.system("rewind cancelled", SystemKind::Info);
            }
            _ => {}
        }
        return None;
    }

    if active_ask.is_some() {
        let grant = active_ask.as_ref().and_then(|ask| ask.grant.clone());
        let decision = match line.trim() {
            "y" | "Y" => PermissionDecision::Allow,
            "a" | "A" => {
                if let Some(g) = grant {
                    permission.grant(g);
                }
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
            permission.set_bypass(true);
            view.set_permission_mode(permission.bypass(), permission.accept_edits());
            view.system("auto-approve enabled", SystemKind::Info);
        }
        ParsedInput::Slash(SlashCommand::AcceptEdits) => {
            permission.set_accept_edits(true);
            view.set_permission_mode(permission.bypass(), permission.accept_edits());
            view.system("accept-edits enabled", SystemKind::Info);
        }
        ParsedInput::Slash(SlashCommand::Resume { id: None }) => {
            show_session_list(view, &handle.session_path());
        }
        ParsedInput::Slash(SlashCommand::Resume { id: Some(id) }) => {
            match resolve_slash_resume(&handle.session_path(), &id) {
                Ok(path) if path == handle.session_path() => {
                    view.system(&format!("already on {id}"), SystemKind::Info);
                }
                Ok(path) => {
                    if session_busy(queue, compact_rx, rewind_rx) {
                        request_cancel(handle, cancel_ack);
                        if queue.busy() {
                            view.set_cancelling();
                        }
                        *after_cancel = AfterCancel::Resume(path);
                    } else if let Some(code) = apply_after_cancel(
                        &mut AfterCancel::Resume(path),
                        handle,
                        events,
                        permission,
                        asks_rx,
                        queue,
                        active_ask,
                        cancel_ack,
                        compact_rx,
                        rewind_rx,
                        pending_line,
                        definition,
                        sampler,
                        max_turns,
                        wiring,
                        view,
                    )
                    .await
                    {
                        return Some(code);
                    }
                }
                Err(err) => view.system(&err, SystemKind::Error),
            }
        }
        ParsedInput::Slash(SlashCommand::Compact) => {
            if session_busy(queue, compact_rx, rewind_rx) {
                view.system(
                    reject_compact_message(compact_rx.is_some()),
                    SystemKind::Error,
                );
                return None;
            }
            let (tx, rx) = oneshot::channel();
            handle.send(SessionCommand::Compact { respond_to: tx });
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
            *pending_rewind = Some(PendingRewind { target });
            let summary = match target {
                Some(target) => format!(
                    "rewind will discard conversation history from prompt {target}; workspace files will not change"
                ),
                None => {
                    "rewind will discard conversation history from the latest prompt; workspace files will not change".into()
                }
            };
            view.system(&summary, SystemKind::Info);
            view.set_confirmation(Some("confirm rewind?"));
        }
        ParsedInput::Slash(SlashCommand::Clear) => {
            if session_busy(queue, compact_rx, rewind_rx) {
                request_cancel(handle, cancel_ack);
                if queue.busy() {
                    view.set_cancelling();
                }
                *after_cancel = AfterCancel::Clear;
            } else if let Some(code) = apply_after_cancel(
                &mut AfterCancel::Clear,
                handle,
                events,
                permission,
                asks_rx,
                queue,
                active_ask,
                cancel_ack,
                compact_rx,
                rewind_rx,
                pending_line,
                definition,
                sampler,
                max_turns,
                wiring,
                view,
            )
            .await
            {
                return Some(code);
            }
        }
        ParsedInput::Slash(SlashCommand::Exit) => {
            if session_busy(queue, compact_rx, rewind_rx) {
                request_cancel(handle, cancel_ack);
                if queue.busy() {
                    view.set_cancelling();
                }
                *after_cancel = AfterCancel::Exit;
            } else {
                handle_exit(handle, false).await;
                return Some(0);
            }
        }
        ParsedInput::Slash(SlashCommand::Unknown(cmd)) => {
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
        let mut queue = PromptQueueView::default();
        let mut active_ask = None;
        let mut cancel_ack = None;
        let mut compact_rx = None;
        let mut rewind_rx = None;
        let mut pending_line = None;
        let mut view = NullView::default();
        replace_session(
            &mut handle,
            &mut events,
            &permission,
            &mut asks_rx,
            &mut queue,
            &mut active_ask,
            &mut cancel_ack,
            &mut compact_rx,
            &mut rewind_rx,
            &mut pending_line,
            &AgentDefinition::builtin(),
            &unused_sampler_config(),
            Some(next_resume),
            None,
            &wiring,
            &mut view,
        )
        .await;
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
        input_tx.send(InputEvent::Line("/exit".into())).unwrap();
        let code = run_session_ui_with_input(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            unused_sampler_config(),
            permission,
            asks_rx,
            Some(resume),
            None,
            Some(input_rx),
            wiring,
        )
        .await;
        assert_eq!(code, 0);
    }
}
