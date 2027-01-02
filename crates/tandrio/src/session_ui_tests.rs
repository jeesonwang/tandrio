use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::cli::resolve_resume_path;
use crate::config::{
    FollowUpBehavior, ProviderCatalog, RunEditCards, ShowTimestamps, ThemePreference,
};
use crate::input::{parse_input, split_continuation, InputPolicy, ParsedInput, SlashCommand};
use crate::permission_ui::InteractivePermission;
use crate::session_ui::{
    apply_restore_rows, apply_setting_cycle, handle_clear, handle_exit, input_event_channel,
    open_session_picker, resume_picker_entries, run_session_loop, run_session_loop_with_factory,
    run_session_ui_with_input, show_settings, terminal_event_channel, AfterCancel, CancelWait,
    CapturedTerminalEvent, InputEvent, InputEventSender, PreparedSession, PromptQueueView,
    SessionFactory, SessionPickerEntry, SessionRuntime, SessionUiOptions, StatusSnapshot,
    TerminalEventCapture, TerminalEventReceiver, TerminalEventSender, TerminalEvents, UiOperation,
    ROUTE_INPUT_QUEUE_CAPACITY,
};
use crate::settings_menu::SettingId;
use crate::tui::{NullView, SessionView, SkillSlashEntry, SystemKind, ToastKind, TuiView};
use crate::ui::{
    ComposerDraft, OverlayAck, OverlayCommand, OverlayKind, OverlayOpen, OverlayRefresh,
};
use chat::ChatStateHandle;
use crossterm::event::{KeyCode, KeyModifiers};
use mcp::{McpServerInfo, McpServerStatus};
use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationResponse, ImageRef, ImageSpan,
    ProviderScope, SessionMetaItem, ToolCall,
};
use sampler::derive_provider_scope;
use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{
    session_event_channel, AgentHost, ExtensionOps, FollowUpRoute, HostError, QueuedKind,
    QueuedPromptView, RewindReport, SamplerConfig, SessionCommand, SessionEvent,
    SessionEventSender, SessionHandle, SessionWiring, TurnKey, TurnOutcome,
};
use skills::{discover, DiscoveryRoots, SkillInfo, SkillsConfig};
use tools::{AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle};

pub(crate) fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ))
}
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::time::{sleep, timeout};

#[path = "session_ui_tests/notifications.rs"]
mod notifications;
#[path = "session_ui_tests/thought_resume.rs"]
mod thought_resume;
#[path = "session_ui_tests/tool_lifecycle.rs"]
mod tool_lifecycle;

#[tokio::test]
async fn responses_read_and_search_finish_on_their_original_tui_rows() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("fixture.txt"), "one needle\n").unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let read = tool_call("read", "read_file", r#"{"file_path":"fixture.txt"}"#);
    let search = tool_call(
        "search|fc_search",
        "grep",
        r#"{"pattern":"needle","path":"fixture.txt"}"#,
    );
    // Responses can report the fc_ item ID on only one of the two packets.
    let final_calls = vec![
        ToolCall {
            id: "read|fc_read".into(),
            ..read.clone()
        },
        ToolCall {
            id: "search".into(),
            ..search.clone()
        },
    ];
    let release = Arc::new(Notify::new());
    let (sampler, _) = scripted_handle(vec![
        ScriptedResponse::PrefixGated {
            prefix: vec![read, search]
                .into_iter()
                .enumerate()
                .map(|(index, call)| SamplingEvent::ToolCallReady {
                    request_id: String::new(),
                    tool_index: index as u32,
                    call,
                })
                .collect(),
            started: Arc::new(Notify::new()),
            release: release.clone(),
            suffix: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("", final_calls.clone()),
            }],
        },
        completed_text("Done."),
    ]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(ApiBackend::Responses, "test", "gpt-5")),
    );
    let mut events = handle.subscribe().unwrap();
    let mut view = TuiView::headless_for_test(80, 24);
    view.begin_turn();
    let _turn = handle
        .submit_prompt("Read and search the test file".into())
        .unwrap();
    let (started, finished, aliases) = timeout(Duration::from_secs(5), async {
        let mut started = Vec::new();
        let mut finished = Vec::new();
        let mut aliases = Vec::new();
        while let Some(event) = events.recv().await {
            view.apply_event(&event);
            match event {
                SessionEvent::ToolStarted { call_id, .. } => {
                    started.push(call_id);
                    if started.len() == 2 {
                        view.draw().unwrap();
                        assert!(view.test_backend().to_string().contains("2 running"));
                        release.notify_one();
                    }
                }
                SessionEvent::ToolFinished {
                    call_id, outcome, ..
                } => finished.push((call_id, outcome)),
                SessionEvent::ToolCallReconciled {
                    call_id,
                    provider_call_id,
                } => {
                    aliases.push((call_id, provider_call_id));
                }
                SessionEvent::TurnEnded { outcome, .. } => {
                    assert!(
                        matches!(outcome, TurnOutcome::Completed { .. }),
                        "{outcome:?}"
                    );
                    break;
                }
                _ => {}
            }
        }
        (started, finished, aliases)
    })
    .await
    .expect("both read-only tools and the next sample should complete");
    view.draw().unwrap();
    let screen = view.test_backend().to_string();
    let persisted: Vec<_> = handle
        .items()
        .await
        .unwrap()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.tool_call_id.clone()),
            _ => None,
        })
        .collect();
    handle.shutdown().await.unwrap();

    assert!(!screen.contains("running"), "{screen}");
    assert!(
        screen.contains("Searched 1 pattern") && screen.contains("Read 1 file"),
        "{screen}"
    );
    assert_eq!(started.len(), 2, "each tool executes once");
    assert_eq!(finished.len(), 2);
    assert_eq!(
        aliases,
        [
            ("read".to_owned(), "read|fc_read".to_owned()),
            ("search|fc_search".to_owned(), "search".to_owned())
        ],
    );
    assert!(
        finished.iter().all(|(id, outcome)| {
            started.contains(id) && *outcome == protocol::InvocationOutcome::Succeeded
        }),
        "{started:?} {finished:?}"
    );
    assert_eq!(
        persisted,
        [final_calls[0].id.clone(), final_calls[1].id.clone()]
    );
}

pub(crate) fn test_sampler_config() -> SamplerConfig {
    SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("k".into()),
        model: "gpt-5".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: 256_000,
        context_window_overridden: true,
        max_completion_tokens: 8_192,
        max_completion_tokens_overridden: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "gpt-5",
            "https://example.invalid/v1",
        )
        .unwrap(),
    }
}

fn test_committed_config() -> shell::CommittedConfig {
    let config = test_sampler_config();
    let model_id = config.model.clone();
    let route = shell::RouteSnapshot {
        route_name: "default".into(),
        model_id: model_id.clone(),
        endpoint: sampler::EndpointUpdate {
            base_url: config.base_url,
            api_key: config.api_key,
            api_backend: config.api_backend,
            auth_scheme: config.auth_scheme,
            headers: config.headers,
            header_values: config.header_values,
            command_cwd: config.command_cwd,
            query_params: config.query_params,
            model: model_id,
            context_window: config.context_window,
            max_completion_tokens: config.max_completion_tokens,
            context_window_overridden: config.context_window_overridden,
            max_completion_tokens_overridden: config.max_completion_tokens_overridden,
            parallel_tool_calls: config.parallel_tool_calls,
            parallel_tool_calls_overridden: config.parallel_tool_calls_overridden,
            model_discovery: config.model_discovery,
            models_url: config.models_url,
            models_inherit_request_config: config.models_inherit_request_config,
            prompt_cache: config.prompt_cache,
            prompt_cache_overrides: config.prompt_cache_overrides,
            include_stream_options: config.include_stream_options,
            accepts_images: config.accepts_images,
        },
        parallel_tool_calls: config.parallel_tool_calls,
        reasoning: true,
        startup_thinking: None,
        thinking_map: Default::default(),
    };
    shell::CommittedConfig {
        revision: 0,
        active_turn: None,
        context_window: route.endpoint.context_window,
        context_window_known: route.endpoint.context_window_overridden,
        max_output: route.endpoint.max_completion_tokens,
        route: route.clone(),
        routes: vec![route],
        effort: None,
        effort_auto: false,
        mode: shell::PermissionMode::Default,
        compact_threshold: config.auto_compact_threshold_percent,
        unavailable_providers: Default::default(),
    }
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn gated_text(started: &Arc<Notify>, release: &Arc<Notify>, text: &str) -> ScriptedResponse {
    ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(text, vec![]),
        }],
    }
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(content, tool_calls),
    }])
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

type ModelFooterLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

struct RecordingView<V: SessionView = NullView> {
    inner: V,
    toasts: Arc<Mutex<Vec<String>>>,
    ticks: Arc<AtomicUsize>,
    terminal_events: Arc<AtomicUsize>,
    ui_ops: Arc<Mutex<Vec<Option<UiOperation>>>>,
    session_pickers: Arc<Mutex<Vec<Option<Vec<SessionPickerEntry>>>>>,
    active_resume_entries: Arc<Mutex<Vec<SessionPickerEntry>>>,
    turn_ended: Arc<AtomicUsize>,
    turn_begun: Arc<AtomicUsize>,
    input_text: Arc<Mutex<Option<String>>>,
    input_spans: Vec<ImageSpan>,
    input_sets: Arc<AtomicUsize>,
    systems: Arc<Mutex<Vec<String>>>,
    system_kinds: Arc<Mutex<Vec<SystemKind>>>,
    delete_overlay: Arc<Mutex<Option<()>>>,
    permission_ask: Arc<Mutex<Option<(String, String)>>>,
    permission_modes: Arc<Mutex<Vec<(bool, bool, bool)>>>,
    queue: Arc<Mutex<PromptQueueView>>,
    users: Arc<Mutex<Vec<String>>>,
    skill_echoes: Arc<Mutex<Vec<(String, String, String)>>>,
    skill_slash_entries: Arc<Mutex<Vec<String>>>,
    hosted: bool,
    cancelling: Arc<AtomicUsize>,
    cancelling_cleared: Arc<AtomicUsize>,
    toast_kinds: Arc<Mutex<Vec<ToastKind>>>,
    tasks_overlays: Arc<Mutex<Vec<Vec<tools::TaskRecordSnapshot>>>>,
    task_log_pages: Arc<Mutex<Vec<tools::TaskLogPage>>>,
    tasks_open: Arc<AtomicBool>,
    exit_warnings: Arc<Mutex<Vec<String>>>,
    fork_overlays: Arc<Mutex<Vec<Option<Option<String>>>>>,
    worktree_details: Arc<Mutex<Vec<String>>>,
    fork_overlay_dirty: Arc<Mutex<Vec<bool>>>,
    headers: Arc<Mutex<Vec<PathBuf>>>,
    bound_changes: Arc<Mutex<Vec<String>>>,
    changes_snapshots: Arc<Mutex<Vec<tools::TurnDiffSnapshot>>>,
    model_footers: ModelFooterLog,
    rail_task_snapshots: Arc<Mutex<Vec<crate::ui::RailTaskSnapshot>>>,
}

impl RecordingView<NullView> {
    fn new() -> Self {
        Self::with_inner(NullView::default())
    }
}

impl<V: SessionView> RecordingView<V> {
    fn with_inner(inner: V) -> Self {
        Self {
            inner,
            toasts: Arc::new(Mutex::new(Vec::new())),
            ticks: Arc::new(AtomicUsize::new(0)),
            terminal_events: Arc::new(AtomicUsize::new(0)),
            ui_ops: Arc::new(Mutex::new(Vec::new())),
            session_pickers: Arc::new(Mutex::new(Vec::new())),
            active_resume_entries: Arc::new(Mutex::new(Vec::new())),
            turn_ended: Arc::new(AtomicUsize::new(0)),
            turn_begun: Arc::new(AtomicUsize::new(0)),
            input_text: Arc::new(Mutex::new(None)),
            input_spans: Vec::new(),
            input_sets: Arc::new(AtomicUsize::new(0)),
            systems: Arc::new(Mutex::new(Vec::new())),
            system_kinds: Arc::new(Mutex::new(Vec::new())),
            delete_overlay: Arc::new(Mutex::new(None)),
            permission_ask: Arc::new(Mutex::new(None)),
            permission_modes: Arc::new(Mutex::new(Vec::new())),
            queue: Arc::new(Mutex::new(PromptQueueView::default())),
            users: Arc::new(Mutex::new(Vec::new())),
            skill_echoes: Arc::new(Mutex::new(Vec::new())),
            skill_slash_entries: Arc::new(Mutex::new(Vec::new())),
            hosted: false,
            cancelling: Arc::new(AtomicUsize::new(0)),
            cancelling_cleared: Arc::new(AtomicUsize::new(0)),
            toast_kinds: Arc::new(Mutex::new(Vec::new())),
            tasks_overlays: Arc::new(Mutex::new(Vec::new())),
            task_log_pages: Arc::new(Mutex::new(Vec::new())),
            tasks_open: Arc::new(AtomicBool::new(false)),
            exit_warnings: Arc::new(Mutex::new(Vec::new())),
            fork_overlays: Arc::new(Mutex::new(Vec::new())),
            worktree_details: Default::default(),
            fork_overlay_dirty: Arc::new(Mutex::new(Vec::new())),
            headers: Arc::new(Mutex::new(Vec::new())),
            bound_changes: Arc::new(Mutex::new(Vec::new())),
            changes_snapshots: Arc::new(Mutex::new(Vec::new())),
            model_footers: Arc::new(Mutex::new(Vec::new())),
            rail_task_snapshots: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl<V: SessionView> SessionView for RecordingView<V> {
    fn echo_user(&mut self, text: &str) {
        self.users.lock().expect("users").push(text.to_string());
        self.inner.echo_user(text);
    }
    fn echo_skill_user(&mut self, prompt_id: &str, name: &str, original_input: &str) {
        self.skill_echoes.lock().expect("skill_echoes").push((
            prompt_id.to_string(),
            name.to_string(),
            original_input.to_string(),
        ));
        self.inner.echo_skill_user(prompt_id, name, original_input);
    }
    fn begin_turn(&mut self) {
        self.turn_begun.fetch_add(1, Ordering::SeqCst);
        self.inner.begin_turn();
    }
    fn apply_event(&mut self, event: &SessionEvent) {
        if matches!(event, SessionEvent::TurnEnded { .. }) {
            self.turn_ended.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.apply_event(event);
    }
    fn system(&mut self, text: &str, kind: SystemKind) {
        self.systems.lock().expect("systems").push(text.to_string());
        self.system_kinds.lock().expect("system_kinds").push(kind);
        self.inner.system(text, kind);
    }
    fn set_permission_ask(&mut self, ask: Option<(&str, &str)>) {
        *self.permission_ask.lock().expect("permission_ask") =
            ask.map(|(name, summary)| (name.to_string(), summary.to_string()));
        self.inner.set_permission_ask(ask);
    }
    fn set_permission_card(&mut self, card: Option<&crate::ui::PermissionCardSnapshot>) {
        *self.permission_ask.lock().expect("permission_ask") = card.map(|card| {
            let summary = card
                .preview
                .as_ref()
                .map(tools::plain_text_preview)
                .unwrap_or_else(|| card.summary.clone());
            (card.name.clone(), summary)
        });
        self.inner.set_permission_card(card);
    }
    fn set_permission_guidance(&mut self, prompt_id: uuid::Uuid, active: bool) {
        self.inner.set_permission_guidance(prompt_id, active);
    }
    fn permission_resolved(&mut self, allowed: bool) {
        self.inner.permission_resolved(allowed);
    }
    fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool, auto_approve: bool) {
        self.permission_modes
            .lock()
            .expect("permission_modes")
            .push((bypass, accept_edits, auto_approve));
        self.inner
            .set_permission_mode(bypass, accept_edits, auto_approve);
    }
    fn bind_permission_session(
        &mut self,
        session_id: &str,
        workspace: Option<&protocol::WorkspaceIdentity>,
    ) {
        self.inner.bind_permission_session(session_id, workspace);
    }
    fn permission_view_session_id(&self) -> Option<String> {
        self.inner.permission_view_session_id()
    }
    fn set_cancelling(&mut self) {
        self.cancelling.fetch_add(1, Ordering::SeqCst);
        self.inner.set_cancelling();
    }
    fn clear_cancelling(&mut self) {
        self.cancelling_cleared.fetch_add(1, Ordering::SeqCst);
        self.inner.clear_cancelling();
    }
    fn set_queue(&mut self, queue: &PromptQueueView) {
        *self.queue.lock().expect("queue") = queue.clone();
        self.inner.set_queue(queue);
    }
    fn set_model(&mut self, model: &str) {
        self.inner.set_model(model);
    }
    fn set_model_footer(
        &mut self,
        model_id: &str,
        provider: &str,
        provider_count: usize,
        thinking: Option<&str>,
    ) {
        self.model_footers
            .lock()
            .expect("model_footers")
            .push((model_id.to_string(), thinking.map(str::to_string)));
        self.inner
            .set_model_footer(model_id, provider, provider_count, thinking);
    }
    fn set_header(&mut self, branch: Option<&str>, cwd: &std::path::Path) {
        self.headers
            .lock()
            .expect("headers")
            .push(cwd.to_path_buf());
        self.inner.set_header(branch, cwd);
    }
    fn bind_changes(&mut self, session_id: &str) {
        self.bound_changes
            .lock()
            .expect("bound_changes")
            .push(session_id.to_string());
        self.inner.bind_changes(session_id);
    }
    fn set_changes(&mut self, snapshot: &tools::TurnDiffSnapshot) {
        self.changes_snapshots
            .lock()
            .expect("changes_snapshots")
            .push(snapshot.clone());
        self.inner.set_changes(snapshot);
    }
    fn set_changes_parent_name(&mut self, name: Option<&str>) {
        self.inner.set_changes_parent_name(name);
    }
    fn bind_rail_tasks(&mut self, session_id: &str, generation: u64) {
        self.inner.bind_rail_tasks(session_id, generation);
    }
    fn seed_child_tasks(&mut self, tasks: HashSet<(String, String)>) {
        self.inner.seed_child_tasks(tasks);
    }
    fn set_rail_task_snapshot(&mut self, snapshot: &crate::ui::RailTaskSnapshot) {
        self.rail_task_snapshots
            .lock()
            .unwrap()
            .push(snapshot.clone());
        self.inner.set_rail_task_snapshot(snapshot);
    }
    fn take_rail_task_refresh_request(&mut self) -> bool {
        self.inner.take_rail_task_refresh_request()
    }
    fn rail_task_metadata_demand(&self) -> bool {
        self.inner.rail_task_metadata_demand()
    }
    fn set_context_window(&mut self, window: Option<u64>) {
        self.inner.set_context_window(window);
    }
    fn replace_items(&mut self, items: &[protocol::ConversationItem]) {
        self.inner.replace_items(items);
    }
    fn reset_usage(&mut self) {
        self.inner.reset_usage();
    }
    fn frame_interval(&self) -> Duration {
        Duration::from_millis(5)
    }
    fn needs_frame(&self) -> bool {
        true
    }
    fn tick(&mut self, now: std::time::Instant) {
        self.ticks.fetch_add(1, Ordering::SeqCst);
        self.inner.tick(now);
    }
    fn input_is_empty(&self) -> bool {
        self.input_text
            .lock()
            .expect("input_text")
            .as_ref()
            .is_none_or(|text| text.is_empty())
    }
    fn clear_input(&mut self) {
        *self.input_text.lock().expect("input_text") = Some(String::new());
        self.input_spans.clear();
        self.inner.clear_input();
    }
    fn input_text(&self) -> String {
        self.input_text
            .lock()
            .expect("input_text")
            .clone()
            .unwrap_or_default()
    }
    fn set_input(&mut self, text: &str) {
        self.input_sets.fetch_add(1, Ordering::SeqCst);
        *self.input_text.lock().expect("input_text") = Some(text.to_string());
        self.input_spans.clear();
        self.inner.set_input(text);
    }
    fn input_draft(&self) -> ComposerDraft {
        ComposerDraft {
            text: self.input_text(),
            image_spans: self.input_spans.clone(),
            image_counter: 0,
        }
    }
    fn set_input_draft(&mut self, draft: &ComposerDraft) {
        self.input_sets.fetch_add(1, Ordering::SeqCst);
        *self.input_text.lock().expect("input_text") = Some(draft.text.clone());
        self.input_spans = draft.image_spans.clone();
        self.inner.set_input_draft(draft);
    }
    fn take_input(&mut self) -> Option<String> {
        Some(
            self.input_text
                .lock()
                .expect("input_text")
                .take()
                .unwrap_or_default(),
        )
    }
    fn set_ui_operation(&mut self, operation: Option<UiOperation>) {
        self.ui_ops.lock().expect("ui_ops").push(operation.clone());
        self.inner.set_ui_operation(operation);
    }
    fn set_session_replace_pending(&mut self, pending: bool) {
        self.inner.set_session_replace_pending(pending);
    }
    fn toast(&mut self, text: &str, _duration: Duration, kind: ToastKind) {
        self.toasts.lock().expect("toasts").push(text.to_string());
        self.toast_kinds.lock().expect("kinds").push(kind);
        self.inner.toast(text, _duration, kind);
    }
    fn set_skill_slash_entries(&mut self, entries: &[SkillSlashEntry]) {
        *self
            .skill_slash_entries
            .lock()
            .expect("skill_slash_entries") = entries
            .iter()
            .map(|e| e.command.trim_start_matches('/').to_string())
            .collect();
        self.inner.set_skill_slash_entries(entries);
    }
    fn overlay(&mut self, cmd: OverlayCommand) -> OverlayAck {
        match cmd {
            OverlayCommand::Open(OverlayOpen::Worktrees { lines }) => {
                *self.worktree_details.lock().unwrap() =
                    lines.into_iter().map(|row| row.details).collect();
                OverlayAck::Hosted
            }
            OverlayCommand::Open(OverlayOpen::Delete) => {
                *self.delete_overlay.lock().expect("delete_overlay") = Some(());
                OverlayAck::Unhosted
            }
            OverlayCommand::Open(OverlayOpen::Resume {
                generation,
                scanning,
                entries,
            }) => {
                *self.active_resume_entries.lock().expect("active_resume") = entries.clone();
                if !scanning || !entries.is_empty() {
                    self.session_pickers
                        .lock()
                        .expect("session_pickers")
                        .push(Some(entries.clone()));
                }
                self.inner
                    .overlay(OverlayCommand::Open(OverlayOpen::Resume {
                        generation,
                        scanning,
                        entries,
                    }))
            }
            OverlayCommand::Refresh(OverlayRefresh::Resume(update)) => {
                match &update {
                    crate::ui::ResumeOverlayUpdate::Scan(scan) => match &scan.status {
                        crate::ui::ResumeScanStatus::Batch(batch) => {
                            let snapshot = {
                                let mut active =
                                    self.active_resume_entries.lock().expect("active_resume");
                                for entry in batch {
                                    if let Some(existing) =
                                        active.iter_mut().find(|e| e.path == entry.path)
                                    {
                                        *existing = entry.clone();
                                    } else {
                                        active.push(entry.clone());
                                    }
                                }
                                active.clone()
                            };
                            self.session_pickers
                                .lock()
                                .expect("session_pickers")
                                .push(Some(snapshot));
                        }
                        crate::ui::ResumeScanStatus::Finished { .. } => {
                            let active = self.active_resume_entries.lock().expect("active_resume");
                            if active.is_empty() {
                                self.session_pickers
                                    .lock()
                                    .expect("session_pickers")
                                    .push(Some(Vec::new()));
                            }
                        }
                        crate::ui::ResumeScanStatus::DirectoryError(_) => {
                            self.active_resume_entries
                                .lock()
                                .expect("active_resume")
                                .clear();
                        }
                    },
                    crate::ui::ResumeOverlayUpdate::Preview { .. } => {}
                    crate::ui::ResumeOverlayUpdate::Reset {
                        scanning, entries, ..
                    } => {
                        *self.active_resume_entries.lock().expect("active_resume") =
                            entries.clone();
                        if !scanning || !entries.is_empty() {
                            self.session_pickers
                                .lock()
                                .expect("session_pickers")
                                .push(Some(entries.clone()));
                        }
                    }
                }
                let _ = self
                    .inner
                    .overlay(OverlayCommand::Refresh(OverlayRefresh::Resume(update)));
                OverlayAck::Hosted
            }
            OverlayCommand::Close(OverlayKind::Resume) => {
                self.active_resume_entries
                    .lock()
                    .expect("active_resume")
                    .clear();
                self.session_pickers
                    .lock()
                    .expect("session_pickers")
                    .push(None);
                let _ = self
                    .inner
                    .overlay(OverlayCommand::Close(OverlayKind::Resume));
                OverlayAck::Hosted
            }
            OverlayCommand::Close(OverlayKind::Delete) => {
                *self.delete_overlay.lock().expect("delete_overlay") = None;
                OverlayAck::Unhosted
            }
            OverlayCommand::Open(OverlayOpen::Tasks { tasks }) => {
                self.tasks_open.store(true, Ordering::SeqCst);
                self.tasks_overlays
                    .lock()
                    .expect("tasks_overlays")
                    .push(tasks);
                OverlayAck::Hosted
            }
            OverlayCommand::Refresh(OverlayRefresh::Tasks { tasks }) => {
                self.tasks_overlays
                    .lock()
                    .expect("tasks_overlays")
                    .push(tasks);
                OverlayAck::Hosted
            }
            OverlayCommand::Refresh(OverlayRefresh::TaskLogPage { page, .. }) => {
                self.task_log_pages
                    .lock()
                    .expect("task_log_pages")
                    .push(page);
                OverlayAck::Hosted
            }
            OverlayCommand::Close(OverlayKind::Tasks) => {
                self.tasks_open.store(false, Ordering::SeqCst);
                OverlayAck::Hosted
            }
            OverlayCommand::Open(OverlayOpen::Fork {
                kind: _,
                title,
                dirty,
            }) => {
                self.fork_overlays
                    .lock()
                    .expect("fork_overlays")
                    .push(Some(title));
                self.fork_overlay_dirty
                    .lock()
                    .expect("fork_overlay_dirty")
                    .push(dirty);
                if self.hosted {
                    OverlayAck::Hosted
                } else {
                    OverlayAck::Unhosted
                }
            }
            OverlayCommand::Close(OverlayKind::Fork) => {
                self.fork_overlays.lock().expect("fork_overlays").push(None);
                if self.hosted {
                    OverlayAck::Hosted
                } else {
                    OverlayAck::Unhosted
                }
            }
            OverlayCommand::CloseAll => {
                self.tasks_open.store(false, Ordering::SeqCst);
                *self.delete_overlay.lock().expect("delete_overlay") = None;
                self.active_resume_entries
                    .lock()
                    .expect("active_resume")
                    .clear();
                self.session_pickers
                    .lock()
                    .expect("session_pickers")
                    .push(None);
                self.fork_overlays.lock().expect("fork_overlays").push(None);
                OverlayAck::Unhosted
            }
            other => self.inner.overlay(other),
        }
    }
    fn overlay_open(&self, kind: OverlayKind) -> bool {
        if kind == OverlayKind::Tasks {
            return self.tasks_open.load(Ordering::SeqCst);
        }
        self.inner.overlay_open(kind)
    }
    fn hosts_overlays(&self) -> bool {
        self.hosted
    }
    fn add_exit_warnings(&mut self, warnings: Vec<String>) {
        self.exit_warnings
            .lock()
            .expect("exit_warnings")
            .extend(warnings);
    }
    fn subagent_submit_settled(
        &mut self,
        session_id: &str,
        draft_generation: u64,
        outcome: Result<(), String>,
    ) {
        self.inner
            .subagent_submit_settled(session_id, draft_generation, outcome);
    }
    fn subagent_cancel_settled(
        &mut self,
        session_id: &str,
        expected_turn_id: Option<&str>,
        outcome: shell::HostCancelOutcome,
    ) {
        self.inner
            .subagent_cancel_settled(session_id, expected_turn_id, outcome);
    }
    fn upgrade_subagent_to_live(&mut self, session_id: &str, agent_path: &str) {
        self.inner.upgrade_subagent_to_live(session_id, agent_path);
    }
}

impl<V: SessionView + TerminalEvents> TerminalEvents for RecordingView<V> {
    fn handle_terminal_at(
        &mut self,
        event: crossterm::event::Event,
        captured_at: std::time::Instant,
    ) -> Option<InputEvent> {
        self.terminal_events.fetch_add(1, Ordering::SeqCst);
        self.inner.handle_terminal_at(event, captured_at)
    }
}

fn hanging_factory(calls: Arc<AtomicUsize>) -> SessionFactory {
    Arc::new(move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { std::future::pending().await })
    })
}

fn live_host_factory(
    cwd: PathBuf,
    permission: Arc<InteractivePermission>,
    done: Arc<AtomicUsize>,
) -> SessionFactory {
    Arc::new(move |target| {
        let cwd = target.cwd.unwrap_or_else(|| cwd.clone());
        let resume_path = target.resume_path;
        let permission = permission.clone();
        let done = done.clone();
        Box::pin(async move {
            let result = async {
                let handle = AgentHost::new_session_with_max_turns(
                    cwd,
                    test_sampler_config(),
                    permission,
                    resume_path,
                    None,
                    test_wiring(),
                )
                .await
                .map_err(|err| err.to_string())?;
                PreparedSession::from_handle(handle).await
            }
            .await;
            done.fetch_add(1, Ordering::SeqCst);
            result
        })
    })
}

fn dummy_handle() -> SessionHandle {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    drop(cmd_rx);
    let (_event_tx, event_rx) = session_event_channel();
    SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "dummy".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/dummy.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
}

pub(crate) fn test_runtime() -> SessionRuntime {
    let (permission, _asks) = InteractivePermission::pair();
    let (subagent_submit_tx, subagent_submit_rx) = mpsc::unbounded_channel();
    let (subagent_cancel_tx, subagent_cancel_rx) = mpsc::unbounded_channel();
    let (resume_scan_tx, resume_scan_rx) = mpsc::unbounded_channel();
    let (resume_preview_tx, resume_preview_rx) = mpsc::unbounded_channel();
    let resume_worker = crate::session_ui::ResumeScanWorker::new(resume_scan_tx);
    SessionRuntime {
        handle: dummy_handle(),
        permission,
        factory: hanging_factory(Arc::new(AtomicUsize::new(0))),
        config_path: None,
        skill_user_dir: None,
        skill_home: None,
        queue: PromptQueueView::default(),
        active_ask: None,
        queued_asks: std::collections::VecDeque::new(),
        active_question: None,
        queued_questions: std::collections::VecDeque::new(),
        guidance_editing_prompt: None,
        cancel_wait: None,
        compact_rx: None,
        rewind_rx: None,
        stale_history: false,
        mcp_rx: None,
        mcp_cache: Vec::new(),
        skills_rx: None,
        skill_toggle_rx: None,
        skills_cache: Vec::new(),
        reload_rx: None,
        deferred_worktrees: None,
        worktree_rx: None,
        delete_rx: None,
        route_receipt: None,
        route_input_queue: std::collections::VecDeque::new(),
        route_request_sequence: 0,
        replaying_route_inputs: false,
        route_input_replay_cancelled: false,
        pending_delete: false,
        pending_rewind: None,
        after_cancel: AfterCancel::None,
        pending_line: None,
        replace_phase: None,
        status: StatusSnapshot {
            model: "gpt-5".into(),
            route_name: "default".into(),
            model_id: "gpt-5".into(),
            reasoning: false,
            thinking: None,
            effort_auto: false,
            thinking_map: std::collections::BTreeMap::new(),
            accepts_images: true,
            max_completion_tokens: 8_192,
            used_tokens: None,
            cache_usage: Default::default(),
            prompt_cache_enabled: true,
            context_window: Some(256_000),
            auto_compact_threshold_percent: 85,
            base_url: "https://example.invalid/v1".into(),
            small_model: shell::SmallModelRoute::Unconfigured,
        },
        catalog: ProviderCatalog {
            prompt_cache_enabled: true,
            providers: Vec::new(),
            warnings: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            implicit_context_window: None,
            implicit_max_completion_tokens: None,
        },
        follow_up: FollowUpBehavior::default(),
        running_key: None,
        echoed: HashSet::new(),
        shown_config_warnings: HashSet::new(),
        reported_completed_tasks: HashSet::new(),
        task_refresh_error: None,
        task_completions: None,
        startup_model: "gpt-5".into(),
        startup_choices: vec!["gpt-5".into()],
        startup_catalog_loaded: false,
        images_omitted_noted: false,
        theme: ThemePreference::Oscura,
        run_edit: RunEditCards::Expanded,
        show_timestamps: ShowTimestamps::On,
        worktree_mode: crate::config::WorktreePreference::Ask,
        worktree_clone_deps: true,
        live_auto_compact_threshold: Arc::new(AtomicU8::new(85)),
        route_memory: crate::session_ui::RouteMemory::from_wiring(
            &test_wiring(),
            &test_sampler_config(),
        ),
        effective_permission: Default::default(),
        in_flight_subagent_cancels: HashSet::new(),
        in_flight_subagent_submits: HashSet::new(),
        subagent_submit_tx,
        subagent_submit_rx,
        subagent_cancel_tx,
        subagent_cancel_rx,
        resume_scan_generation: 0,
        resume_overlay_active: false,
        resume_scanned_paths: std::collections::BTreeMap::new(),
        resume_scan_rx,
        resume_preview_tx,
        resume_preview_rx,
        resume_worker,
        resume_scan_hooks: None,
    }
}

fn startup_labels(rt: &SessionRuntime) -> Vec<String> {
    rt.startup_choices
        .iter()
        .map(|model| model.label())
        .collect()
}

fn runtime_at(path: &std::path::Path) -> SessionRuntime {
    let mut rt = test_runtime();
    rt.config_path = Some(path.to_path_buf());
    rt.startup_model = "gpt-5".into();
    rt.startup_choices = vec!["gpt-5".into()];
    rt.theme = ThemePreference::Oscura;
    rt.run_edit = RunEditCards::Expanded;
    rt.live_auto_compact_threshold = Arc::new(AtomicU8::new(85));
    rt
}

async fn pump_resume_events(
    rt: &mut SessionRuntime,
    view: &mut dyn SessionView,
    expect_scan_finish: bool,
) {
    let mut saw_finish = !expect_scan_finish;
    loop {
        while let Ok(ev) = rt.resume_preview_rx.try_recv() {
            rt.handle_resume_preview_event(ev, view);
        }
        if saw_finish {
            while let Ok(ev) = rt.resume_scan_rx.try_recv() {
                rt.handle_resume_scan_event(ev, view);
            }
            break;
        }
        let ev = timeout(Duration::from_secs(5), rt.resume_scan_rx.recv())
            .await
            .expect("timed out waiting for resume scan event")
            .expect("resume scan channel closed");
        let is_terminal = matches!(
            ev.update.status,
            crate::ui::ResumeScanStatus::Finished { .. }
                | crate::ui::ResumeScanStatus::DirectoryError(_)
        );
        rt.handle_resume_scan_event(ev, view);
        if is_terminal {
            saw_finish = true;
        }
    }
}

pub(crate) fn runtime_with_mailbox() -> (SessionRuntime, mpsc::UnboundedReceiver<SessionCommand>) {
    let mut rt = test_runtime();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    rt.handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "dummy".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/dummy.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    (rt, cmd_rx)
}

async fn run_context_command(
    result: Result<shell::ContextReport, String>,
    hosted: bool,
) -> RecordingView {
    let (mut runtime, mut commands) = runtime_with_mailbox();
    let responder = tokio::spawn(async move {
        match commands.recv().await {
            Some(SessionCommand::ContextSnapshot { respond_to }) => {
                let _ = respond_to.send(result);
            }
            _ => panic!("/context did not request a context snapshot"),
        }
    });
    let mut view = RecordingView::new();
    view.hosted = hosted;
    runtime
        .dispatch_input(InputEvent::Line("/context".into()), &mut view)
        .await;
    responder.await.expect("context snapshot responder");
    view
}

fn context_report_with_sensitive_history() -> shell::ContextReport {
    shell::ContextReport {
        model: "gpt-5".into(),
        window: Some(64_000),
        used: Some(100),
        estimate: Some(100),
        provider: true,
        threshold: 80,
        breakdown: shell::Breakdown {
            sources: vec![shell::SourceRow {
                name: "Other tools".into(),
                tokens: 30,
                items: vec![(
                    "RAW_TOOL_CANARY /private/tandrio/secret \u{1b}[31m中文".into(),
                    30,
                )],
            }],
            prompts: vec![shell::PromptRow {
                index: Some(7),
                ordinal: 0,
                input: 20,
                reply: 10,
                tools: 30,
                items: vec![
                    (
                        "RAW_PROMPT_CANARY /private/tandrio/secret \u{1b}[2K中文".into(),
                        20,
                    ),
                    ("Tool result RAW_TOOL_CANARY SECRET_KEY".into(), 30),
                ],
            }],
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn context_command_paths_use_expected_output_channels_and_redact_output() {
    let hosted_unavailable = run_context_command(Ok(shell::ContextReport::default()), true).await;
    assert_eq!(
        *hosted_unavailable.toasts.lock().unwrap(),
        [shell::CONTEXT_UNAVAILABLE]
    );
    assert_eq!(
        *hosted_unavailable.toast_kinds.lock().unwrap(),
        [ToastKind::Danger]
    );
    assert!(hosted_unavailable.systems.lock().unwrap().is_empty());

    let unhosted_unavailable =
        run_context_command(Ok(shell::ContextReport::default()), false).await;
    assert_eq!(
        *unhosted_unavailable.systems.lock().unwrap(),
        [shell::CONTEXT_UNAVAILABLE]
    );
    assert_eq!(
        *unhosted_unavailable.system_kinds.lock().unwrap(),
        [SystemKind::Error]
    );
    assert!(unhosted_unavailable.toasts.lock().unwrap().is_empty());

    let hosted_error = run_context_command(Err("query failed".into()), true).await;
    assert_eq!(
        *hosted_error.toasts.lock().unwrap(),
        ["context usage query failed: query failed. Retry /context after the current turn."]
    );
    assert_eq!(
        *hosted_error.toast_kinds.lock().unwrap(),
        [ToastKind::Danger]
    );
    assert!(hosted_error.systems.lock().unwrap().is_empty());

    let success = run_context_command(Ok(context_report_with_sensitive_history()), false).await;
    let output = success.systems.lock().unwrap().clone();
    assert_eq!(output.len(), 1);
    assert_eq!(*success.system_kinds.lock().unwrap(), [SystemKind::Info]);
    assert!(success.toasts.lock().unwrap().is_empty());
    assert!(output[0].contains("Context Details"));
    for needle in [
        "RAW_PROMPT_CANARY",
        "RAW_TOOL_CANARY",
        "/private/",
        "SECRET_KEY",
        "\u{1b}",
    ] {
        assert!(
            !output[0].contains(needle),
            "sensitive text leaked: {needle}"
        );
    }
}

fn image_span(id: &str, start: usize, end: usize, placeholder: &str) -> ImageSpan {
    ImageSpan {
        id: id.into(),
        start,
        end,
        placeholder: placeholder.into(),
        image: ImageRef::path(format!("/tmp/{id}.png")),
    }
}

fn set_recorded_draft(view: &mut RecordingView, text: &str, spans: Vec<ImageSpan>) {
    view.set_input_draft(&ComposerDraft {
        text: text.into(),
        image_spans: spans,
        image_counter: 0,
    });
}

fn wait_item(id: &str, text: &str) -> QueuedPromptView {
    QueuedPromptView {
        prompt_id: id.into(),
        preview: text.into(),
        text: text.into(),
        image_spans: Vec::new(),
        kind: QueuedKind::Prompt,
        inject: false,
        leased: false,
    }
}

fn review_skill() -> SkillInfo {
    SkillInfo {
        name: "review".into(),
        description: "Review the diff.".into(),
        path: PathBuf::from("/repo/.tandrio/skills/review/SKILL.md"),
        base_directory: PathBuf::from("/repo/.tandrio/skills/review"),
        model_base_directory: ".tandrio/skills/review".into(),
        source: "/repo/.tandrio/skills".into(),
        model_source: ".tandrio/skills".into(),
        hash: "h".into(),
        enabled: true,
        user_invocable: true,
        disable_model_invocation: false,
        argument_hint: None,
    }
}

fn dump_users(users: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    users.lock().expect("users").clone()
}

fn spawn_idle_handle_at(session_path: PathBuf) -> SessionHandle {
    spawn_idle_handle_with_reload_result(session_path, Some(Err("busy".into())))
}

fn spawn_idle_handle_with_reload_result(
    session_path: PathBuf,
    reload_result: Option<Result<String, String>>,
) -> SessionHandle {
    spawn_idle_handle_with_command_results(
        session_path,
        reload_result,
        Some(Ok(false)),
        Some(RewindReport::default()),
        Err("session shut down".into()),
    )
}

fn spawn_idle_handle_with_command_results(
    session_path: PathBuf,
    reload_result: Option<Result<String, String>>,
    compact_result: Option<Result<bool, String>>,
    rewind_result: Option<RewindReport>,
    kill_result: Result<tools::KillOutcome, String>,
) -> SessionHandle {
    let cwd = session_path
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(kill_result.clone());
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::Delete { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::Compact { respond_to, .. } => {
                    if let Some(result) = &compact_result {
                        let _ = respond_to.send(result.clone());
                    }
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    if let Some(report) = &rewind_result {
                        let _ = respond_to.send(report.clone());
                    }
                }
                SessionCommand::ReloadResources { respond_to, .. } => {
                    if let Some(result) = &reload_result {
                        let _ = respond_to.send(result.clone());
                    }
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. }
                | SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_idle_handle_at does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(event_tx);
    });
    SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "idle".into(),
        cwd,
        session_path,
        Arc::new(AtomicPermission::deny_by_default()),
    )
}

fn spawn_latched_handle(open: oneshot::Receiver<()>) -> SessionHandle {
    spawn_latched_handle_at(open, PathBuf::from("/tmp/latched.jsonl"), false)
}

fn spawn_latched_handle_at(
    open: oneshot::Receiver<()>,
    session_path: PathBuf,
    emit_queued: bool,
) -> SessionHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    tokio::spawn(async move {
        let mut gate = Some(open);
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    if let Some(rx) = gate.take() {
                        let _ = rx.await;
                    }
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::Compact {
                    focus: _,
                    respond_to,
                } => {
                    let _ = respond_to.send(Ok(false));
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::default());
                }
                SessionCommand::Prompt {
                    prompt_id,
                    respond_to,
                    ..
                }
                | SessionCommand::SkillPrompt {
                    prompt_id,
                    respond_to,
                    ..
                } => {
                    if emit_queued {
                        let _ = event_tx.send(SessionEvent::PromptQueueState {
                            running_prompt_id: Some(prompt_id),
                            running_key: None,
                            queued: vec![QueuedPromptView {
                                prompt_id: "queued".into(),
                                preview: "queued".into(),
                                text: "queued".into(),
                                kind: QueuedKind::Prompt,
                                inject: false,
                                leased: false,
                                image_spans: Vec::new(),
                            }],
                        });
                    }
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::Delete { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReloadResources { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. }
                | SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_latched_handle_at does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(event_tx);
    });
    let cwd = session_path
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "latched".into(),
        cwd,
        session_path,
        Arc::new(AtomicPermission::deny_by_default()),
    )
}

async fn spawn_scripted(
    scripts: Vec<ScriptedResponse>,
    permission: Arc<dyn PermissionHandle>,
) -> (SessionHandle, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(cwd, sampler, chat, permission, test_wiring());
    (handle, dir)
}

struct NotifyOnRequest {
    inner: Arc<InteractivePermission>,
    hit: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl PermissionHandle for NotifyOnRequest {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        let fut = self.inner.request(name, summary, grant);
        self.hit.notify_one();
        fut.await
    }

    fn set_bypass(&self, on: bool) {
        self.inner.set_bypass(on);
    }

    fn bypass(&self) -> bool {
        self.inner.bypass()
    }

    fn set_accept_edits(&self, on: bool) {
        self.inner.set_accept_edits(on);
    }

    fn accept_edits(&self) -> bool {
        self.inner.accept_edits()
    }

    fn grant(&self, grant: PermissionGrant) {
        self.inner.grant(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.inner.is_granted(grant)
    }
}

#[test]
fn parse_slash_commands() {
    assert!(matches!(
        parse_input("/help"),
        ParsedInput::Slash(SlashCommand::Help)
    ));
    assert!(matches!(
        parse_input("/exit"),
        ParsedInput::Slash(SlashCommand::Exit)
    ));
    assert!(matches!(
        parse_input("/quit"),
        ParsedInput::Slash(SlashCommand::Exit)
    ));
    assert!(matches!(
        parse_input("/permissions"),
        ParsedInput::Slash(SlashCommand::Permissions { mode: None })
    ));
    assert!(matches!(
        parse_input("/permissions default"),
        ParsedInput::Slash(SlashCommand::Permissions {
            mode: Some(shell::PermissionMode::Default)
        })
    ));
    assert!(matches!(
        parse_input("/permissions accept-edits"),
        ParsedInput::Slash(SlashCommand::Permissions {
            mode: Some(shell::PermissionMode::AcceptEdits)
        })
    ));
    assert!(matches!(
        parse_input("/permissions auto"),
        ParsedInput::Slash(SlashCommand::Permissions {
            mode: Some(shell::PermissionMode::Auto)
        })
    ));
    assert!(matches!(
        parse_input("/permissions always-approve"),
        ParsedInput::Slash(SlashCommand::Permissions {
            mode: Some(shell::PermissionMode::Bypass)
        })
    ));
    assert!(matches!(
        parse_input("/always-approve"),
        ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/always-approve"
    ));
    assert!(matches!(
        parse_input("/accept-edits"),
        ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/accept-edits"
    ));
    assert!(matches!(
        parse_input("/auto"),
        ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/auto"
    ));
    assert!(matches!(
        parse_input("/clear"),
        ParsedInput::Slash(SlashCommand::Clear)
    ));
    assert!(matches!(
        parse_input("/compact"),
        ParsedInput::Slash(SlashCommand::Compact { focus: None })
    ));
    assert!(matches!(
        parse_input("/rewind"),
        ParsedInput::Slash(SlashCommand::Rewind)
    ));
    assert!(matches!(
        parse_input("/rewind "),
        ParsedInput::Slash(SlashCommand::Rewind)
    ));
    assert!(matches!(
        parse_input("/rewind 3"),
        ParsedInput::Slash(SlashCommand::Rewind)
    ));
    assert!(matches!(
        parse_input("/rewind 1 extra"),
        ParsedInput::Slash(SlashCommand::Rewind)
    ));
    assert!(matches!(
        parse_input("/resume"),
        ParsedInput::Slash(SlashCommand::Resume)
    ));
    assert!(matches!(
        parse_input("/resume abc"),
        ParsedInput::Slash(SlashCommand::InvalidUsage {
            command: "/resume",
            usage: "/resume"
        })
    ));
    assert!(matches!(
        parse_input("/mcp"),
        ParsedInput::Slash(SlashCommand::McpList)
    ));
    assert!(matches!(
        parse_input("/mcp reconnect docs"),
        ParsedInput::Slash(SlashCommand::McpReconnect(ref s)) if s == "docs"
    ));
    assert!(matches!(
        parse_input("/skills"),
        ParsedInput::Slash(SlashCommand::SkillsList)
    ));
    assert!(matches!(
        parse_input("/skills reload"),
        ParsedInput::Slash(SlashCommand::SkillsReload)
    ));
    assert!(matches!(
        parse_input("/skills review a  \"b c\""),
        ParsedInput::Slash(SlashCommand::SkillInvoke { ref name, ref args })
            if name == "review" && args == "a  \"b c\""
    ));
    assert!(matches!(
        parse_input("/copy"),
        ParsedInput::Slash(SlashCommand::Copy)
    ));
    assert!(matches!(
        parse_input("/copy last"),
        ParsedInput::Slash(SlashCommand::Copy)
    ));
    assert!(matches!(
        parse_input("/copy foo"),
        ParsedInput::Slash(SlashCommand::InvalidUsage {
            command: "/copy",
            usage: "/copy [last]"
        })
    ));
    assert!(matches!(
        parse_input("/status"),
        ParsedInput::Slash(SlashCommand::Status)
    ));
    assert!(matches!(
        parse_input("/status extra"),
        ParsedInput::Slash(SlashCommand::InvalidUsage {
            command: "/status",
            usage: "/status"
        })
    ));
    assert!(matches!(
        parse_input("/model"),
        ParsedInput::Slash(SlashCommand::Model { id: None })
    ));
    assert!(matches!(
        parse_input("/model gpt-5-mini"),
        ParsedInput::Slash(SlashCommand::Model { id: Some(ref s) }) if s == "gpt-5-mini"
    ));
    assert!(matches!(
        parse_input("/model gpt-5-mini extra"),
        ParsedInput::Slash(SlashCommand::InvalidUsage {
            command: "/model",
            usage: "/model [provider/id | --small <model|none>]"
        })
    ));
    assert!(matches!(
        parse_input("/model --small qwen3:8b"),
        ParsedInput::Slash(SlashCommand::SmallModel { id: Some(ref s) }) if s == "qwen3:8b"
    ));
    assert!(matches!(
        parse_input("/model --small none"),
        ParsedInput::Slash(SlashCommand::SmallModel { id: None })
    ));
    assert!(matches!(
        parse_input("/skill"),
        ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/skill"
    ));
    assert!(matches!(
        parse_input("/help"),
        ParsedInput::Slash(SlashCommand::Help)
    ));
    assert!(matches!(
        parse_input("/yes"),
        ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/yes"
    ));
    assert!(matches!(
        parse_input("/review a  \"b c\""),
        ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/review a  \"b c\""
    ));
    assert!(matches!(
        parse_input(" /permissions"),
        ParsedInput::Prompt(_)
    )); // 前导空格不当命令
    assert!(matches!(parse_input("hello"), ParsedInput::Prompt(s) if s == "hello"));
}

fn last_session_meta(path: &std::path::Path) -> Option<SessionMetaItem> {
    let text = std::fs::read_to_string(path).unwrap();
    text.lines()
        .rev()
        .find_map(|line| match serde_json::from_str(line) {
            Ok(ConversationItem::SessionMeta(meta)) => Some(meta),
            _ => None,
        })
}

async fn wait_for_recorded(texts: &Arc<Mutex<Vec<String>>>, expected: &str) {
    timeout(Duration::from_secs(2), async {
        loop {
            if texts
                .lock()
                .expect("recorded")
                .iter()
                .any(|text| text == expected)
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {expected:?}"));
}

#[tokio::test]
async fn rename_title_appends_session_meta_and_reports_plain_text() {
    let (handle, workspace) = spawn_scripted(
        vec![completed_text("ok")],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let cwd = workspace.path();
    let path = cwd.join("session.jsonl");
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, _toasts, _overlay) =
        spawn_recording_ui(handle, factory, None).await;

    input_tx
        .send(InputEvent::Line("/rename Fix picker wrap".into()))
        .unwrap();
    wait_for_recorded(&systems, "renamed").await;
    assert_eq!(
        last_session_meta(&path),
        Some(SessionMetaItem {
            title: Some("Fix picker wrap".into()),
            manual: true,
            creation_source: None,
        })
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn rename_reset_appends_null_title() {
    let (handle, workspace) = spawn_scripted(
        vec![completed_text("ok")],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let cwd = workspace.path();
    let path = cwd.join("session.jsonl");
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, _toasts, _overlay) =
        spawn_recording_ui(handle, factory, None).await;

    input_tx
        .send(InputEvent::Line("/rename Fix picker wrap".into()))
        .unwrap();
    wait_for_recorded(&systems, "renamed").await;
    input_tx
        .send(InputEvent::Line("/rename --reset".into()))
        .unwrap();
    wait_for_recorded(
        &systems,
        "title reset; auto-generating a title requires a small model (/model --small <model>)",
    )
    .await;
    assert_eq!(
        last_session_meta(&path),
        Some(SessionMetaItem {
            title: None,
            manual: false,
            creation_source: None,
        })
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn rename_bare_prints_title_and_usage() {
    let (handle, workspace) = spawn_scripted(
        vec![completed_text("ok")],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let cwd = workspace.path();
    let path = cwd.join("session.jsonl");
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, r#"{{"type":"user","content":"hello from user"}}"#).unwrap();
    }
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, toasts, _overlay) = spawn_recording_ui(handle, factory, None).await;

    input_tx.send(InputEvent::Line("/rename".into())).unwrap();
    wait_for_recorded(&systems, "title: hello from user").await;
    wait_for_recorded(&systems, "usage: /rename [title | --reset]").await;
    assert_eq!(last_session_meta(&path), None);
    assert!(
        !toasts
            .lock()
            .expect("toasts")
            .iter()
            .any(|text| text == "renamed" || text == "title reset"),
        "bare /rename on NullView must not persist"
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn rename_bare_does_not_append() {
    let (handle, workspace) = spawn_scripted(
        vec![completed_text("ok")],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let cwd = workspace.path();
    let path = cwd.join("session.jsonl");
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, toasts, _overlay) = spawn_recording_ui(handle, factory, None).await;

    input_tx.send(InputEvent::Line("/rename".into())).unwrap();
    sleep(Duration::from_millis(80)).await;
    assert_eq!(last_session_meta(&path), None);
    assert!(
        !toasts
            .lock()
            .expect("toasts")
            .iter()
            .any(|text| text == "renamed" || text == "title reset"),
        "bare /rename must not persist"
    );
    assert!(
        !systems
            .lock()
            .expect("systems")
            .iter()
            .any(|text| text.contains("unknown command: /rename")),
        "bare /rename is a known command"
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn rename_is_allowed_while_busy() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (handle, workspace) = spawn_scripted(
        vec![ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("ok", vec![]),
            }],
        }],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let cwd = workspace.path();
    let path = cwd.join("session.jsonl");
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, toasts, _overlay) =
        spawn_recording_ui(handle, factory, Some("hello".into())).await;

    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn should start");
    input_tx
        .send(InputEvent::Line("/rename Fix picker wrap".into()))
        .unwrap();
    wait_for_recorded(&systems, "renamed").await;
    assert_eq!(
        last_session_meta(&path),
        Some(SessionMetaItem {
            title: Some("Fix picker wrap".into()),
            manual: true,
            creation_source: None,
        })
    );
    assert!(
        !systems
            .lock()
            .expect("systems")
            .iter()
            .chain(toasts.lock().expect("toasts").iter())
            .any(|text| text.contains("busy")),
        "/rename must not toast busy"
    );

    release.notify_one();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn rename_truncates_title_to_preview_chars() {
    let (handle, workspace) = spawn_scripted(
        vec![completed_text("ok")],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let cwd = workspace.path();
    let path = cwd.join("session.jsonl");
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, _toasts, _overlay) =
        spawn_recording_ui(handle, factory, None).await;
    let title = "R".repeat(chat::SESSION_PREVIEW_TITLE_CHARS + 8);

    input_tx
        .send(InputEvent::Line(format!("/rename {title}")))
        .unwrap();
    wait_for_recorded(&systems, "renamed").await;
    assert_eq!(
        last_session_meta(&path).and_then(|meta| meta.title),
        Some("R".repeat(chat::SESSION_PREVIEW_TITLE_CHARS))
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

async fn spawn_recording_ui_tracked(
    handle: SessionHandle,
    factory: SessionFactory,
    first_prompt: Option<String>,
    draft: Option<String>,
) -> (
    tokio::task::JoinHandle<i32>,
    InputEventSender,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<PromptQueueView>>,
    Arc<Mutex<Option<String>>>,
) {
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    if let Some(draft) = draft {
        *view.input_text.lock().expect("input_text") = Some(draft);
    }
    let systems = view.systems.clone();
    let toasts = view.toasts.clone();
    let queue = view.queue.clone();
    let input_text = view.input_text.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            first_prompt,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });
    (ui, input_tx, systems, toasts, queue, input_text)
}

async fn wait_for_queued_count(queue: &Arc<Mutex<PromptQueueView>>, n: usize) {
    timeout(Duration::from_secs(2), async {
        loop {
            if queue.lock().expect("queue").queued.len() >= n {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {n} queued prompts"));
}

#[tokio::test]
async fn queue_empty_prints_queue_empty() {
    let (handle, _workspace) = spawn_scripted(
        vec![completed_text("ok")],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, toasts, _, _) =
        spawn_recording_ui_tracked(handle, factory, None, None).await;

    input_tx.send(InputEvent::Line("/queue".into())).unwrap();
    wait_for_recorded(&systems, "queue empty").await;
    assert!(
        !toasts
            .lock()
            .expect("toasts")
            .iter()
            .any(|text| text == "queue empty"),
        "NullView dumps queue empty as a system line"
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn queue_null_view_prints_preview_fifo() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (handle, _workspace) = spawn_scripted(
        vec![
            ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("ok", vec![]),
                }],
            },
            completed_text("two"),
            completed_text("three"),
        ],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, _, queue, _) =
        spawn_recording_ui_tracked(handle, factory, Some("running".into()), None).await;

    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn should start");
    // Exercise the FIFO queue explicitly while steering is the default.
    input_tx.send(InputEvent::Line("/steer".into())).unwrap();
    input_tx
        .send(InputEvent::Line("first-queued".into()))
        .unwrap();
    input_tx
        .send(InputEvent::Line("second-queued".into()))
        .unwrap();
    wait_for_queued_count(&queue, 2).await;

    input_tx.send(InputEvent::Line("/queue".into())).unwrap();
    wait_for_recorded(&systems, "1. first-queued").await;
    wait_for_recorded(&systems, "2. second-queued").await;

    release.notify_one();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn queue_take_replaces_draft_and_reports_plain_text() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (handle, _workspace) = spawn_scripted(
        vec![
            ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("ok", vec![]),
                }],
            },
            completed_text("two"),
            completed_text("three"),
        ],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, _, queue, input_text) = spawn_recording_ui_tracked(
        handle,
        factory,
        Some("running".into()),
        Some("old draft".into()),
    )
    .await;

    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn should start");
    // Exercise the FIFO queue explicitly while steering is the default.
    input_tx.send(InputEvent::Line("/steer".into())).unwrap();
    input_tx
        .send(InputEvent::Line("first-queued".into()))
        .unwrap();
    let indented = format!("{}second-queued", " ".repeat(80));
    input_tx.send(InputEvent::Line(indented.clone())).unwrap();
    wait_for_queued_count(&queue, 2).await;
    let prompt_id = queue.lock().expect("queue").queued[0].prompt_id.clone();

    input_tx.send(InputEvent::QueueTake(prompt_id)).unwrap();
    wait_for_recorded(&systems, "replaced draft").await;
    timeout(Duration::from_secs(2), async {
        loop {
            if input_text.lock().expect("input_text").as_deref() == Some("first-queued") {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("take must replace the draft with queued text");
    wait_for_queued_count_eq(&queue, 1).await;
    // Indentation must survive editing, but must not consume the whole preview.
    {
        let queue = queue.lock().expect("queue");
        let row = &queue.queued[0];
        assert_eq!(row.text, indented);
        let mut tui = TuiView::headless_for_test(80, 24);
        tui.set_queue(&queue);
        tui.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        tui.draw().unwrap();
        assert!(tui.test_backend().to_string().contains("second-queued"));
        assert_eq!(
            tui.handle_crossterm(crate::tui::test_support::key('d')),
            Some(InputEvent::QueueRemove(row.prompt_id.clone()))
        );
    }

    release.notify_one();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

async fn wait_for_queued_count_eq(queue: &Arc<Mutex<PromptQueueView>>, n: usize) {
    timeout(Duration::from_secs(2), async {
        loop {
            if queue.lock().expect("queue").queued.len() == n {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected queued count {n}"));
}

#[test]
fn mid_turn_can_submit() {
    assert!(InputPolicy { turn_running: true }.can_submit());
    assert!(InputPolicy {
        turn_running: false
    }
    .can_submit());
}

#[tokio::test]
async fn mid_turn_submit_does_not_echo_until_started() {
    let mut rt = test_runtime();
    rt.queue.running_prompt_id = Some("running".into());
    assert!(rt.queue.busy());

    let mut view = RecordingView::new();
    let users = view.users.clone();
    rt.handle_line("later".into(), &mut view).await;
    let dumped = dump_users(&users);
    assert!(
        !dumped.iter().any(|text| text.contains("later")),
        "queued follow-up must not echo immediately: {dumped:?}"
    );

    rt.apply_prompt_lifecycle(
        &SessionEvent::PromptStarted {
            prompt_id: "q1".into(),
            text: "later".into(),
            skill_name: None,
        },
        &mut view,
    );
    let dumped = dump_users(&users);
    assert!(
        dumped.iter().any(|text| text.contains("later")),
        "PromptStarted must echo the queued user: {dumped:?}"
    );

    rt.handle_line("injected".into(), &mut view).await;
    let dumped = dump_users(&users);
    assert!(
        !dumped.iter().any(|text| text.contains("injected")),
        "busy submit must not echo before PromptSteered: {dumped:?}"
    );
    rt.apply_prompt_lifecycle(
        &SessionEvent::PromptSteered {
            prompt_id: "s1".into(),
            text: "injected".into(),
        },
        &mut view,
    );
    let dumped = dump_users(&users);
    assert!(
        dumped.iter().any(|text| text.contains("injected")),
        "PromptSteered must echo the injected user: {dumped:?}"
    );
}

#[test]
fn queued_turn_clock_starts_on_prompt_started_not_turn_ended() {
    let mut rt = test_runtime();
    let mut view = RecordingView::new();
    let begun = view.turn_begun.clone();
    rt.queue.queued.push(QueuedPromptView {
        prompt_id: "next".into(),
        preview: "next".into(),
        text: "next".into(),
        kind: QueuedKind::Prompt,
        inject: false,
        leased: false,
        image_spans: Vec::new(),
    });
    rt.apply_prompt_lifecycle(
        &SessionEvent::TurnEnded {
            report: None,
            prompt_id: "prior".into(),
            outcome: TurnOutcome::Cancelled,
        },
        &mut view,
    );
    assert_eq!(begun.load(Ordering::SeqCst), 0);
    rt.apply_prompt_lifecycle(
        &SessionEvent::PromptStarted {
            prompt_id: "next".into(),
            text: "next".into(),
            skill_name: None,
        },
        &mut view,
    );
    assert_eq!(begun.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn deferred_edit_is_sent_as_one_command() {
    let (mut rt, mut rx) = runtime_with_mailbox();
    rt.dispatch_input(
        InputEvent::QueueEdit {
            prompt_id: "item".into(),
            text: "edited".into(),
            image_spans: vec![],
            then: crate::ui::QueueEditThen::Defer,
        },
        &mut RecordingView::new(),
    )
    .await;
    assert!(
        matches!(rx.try_recv(), Ok(SessionCommand::QueueEditDeferred { prompt_id, text, .. }) if prompt_id == "item" && text == "edited")
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn queue_edit_steer_keeps_drain_fallback_for_stale_target() {
    let mut rt = test_runtime();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    rt.handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "dummy".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/dummy.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    rt.running_key = Some(TurnKey {
        prompt_id: "prior".into(),
        generation: 1,
    });
    rt.dispatch_input(
        InputEvent::QueueEdit {
            prompt_id: "next".into(),
            text: "edited".into(),
            image_spans: Vec::new(),
            then: crate::ui::QueueEditThen::Steer,
        },
        &mut RecordingView::new(),
    )
    .await;
    assert!(matches!(
        cmd_rx.recv().await,
        Some(SessionCommand::QueueEdit { drain: true, .. })
    ));
    assert!(matches!(
        cmd_rx.recv().await,
        Some(SessionCommand::QueueSteer { .. })
    ));
}

fn ctrl_c(editing: bool, id: Option<&str>, stash: Option<&str>) -> InputEvent {
    InputEvent::CtrlC {
        queue_edit_aborted: editing,
        editing_prompt_id: id.map(str::to_string),
        edit_stash: stash.map(|text| ComposerDraft {
            text: text.to_string(),
            image_spans: Vec::new(),
            image_counter: 0,
        }),
    }
}

fn apply_restore_rows_from_wait(
    wait: &mut Option<CancelWait>,
    view: &mut dyn SessionView,
    rows: Vec<shell::RestoredQueueItem>,
) {
    let capture = wait.take().and_then(|pending| pending.restore);
    apply_restore_rows(view, capture, &rows);
}

#[tokio::test]
async fn ctrl_c_restores_queue_text_without_submit() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "a"), wait_item("B", "b")];
    let mut view = RecordingView::new();
    view.set_input("D");
    let code = rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    assert!(code.is_none());
    assert_eq!(view.input_text(), "D");
    let respond_to = match cmd_rx.try_recv() {
        Ok(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: true,
            respond_to,
        }) => respond_to,
        other => panic!("expected quiet cancel, ok={}", other.is_ok()),
    };
    assert!(cmd_rx.try_recv().is_err());
    assert!(rt.cancel_wait.as_ref().is_some_and(|wait| wait.exit_ack));
    assert!(view.cancelling.load(Ordering::SeqCst) > 0);
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![
            shell::RestoredQueueItem {
                prompt_id: "A".into(),
                text: "a".into(),
                image_spans: Vec::new(),
            },
            shell::RestoredQueueItem {
                prompt_id: "B".into(),
                text: "b".into(),
                image_spans: Vec::new(),
            },
        ],
    );
    assert_eq!(view.input_text(), "a\nb\nD");
    let _ = respond_to;
}

#[tokio::test]
async fn ctrl_c_restore_keeps_unsaved_edit_then_stash() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "saved-a"), wait_item("B", "b")];
    let mut view = RecordingView::new();
    view.set_input("A2");
    rt.dispatch_input(ctrl_c(true, Some("A"), Some("D")), &mut view)
        .await;
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: true,
            ..
        })
    ));
    assert!(cmd_rx.try_recv().is_err(), "must not also Abort");
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![
            shell::RestoredQueueItem {
                prompt_id: "A".into(),
                text: "saved-a".into(),
                image_spans: Vec::new(),
            },
            shell::RestoredQueueItem {
                prompt_id: "B".into(),
                text: "b".into(),
                image_spans: Vec::new(),
            },
        ],
    );
    assert_eq!(view.input_text(), "A2\nb\nD");
}

#[tokio::test]
async fn idle_ctrl_c_restores_queue_without_ack() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.queued = vec![wait_item("A", "a")];
    let mut view = RecordingView::new();
    view.set_input("D");
    let cancelling = view.cancelling.clone();
    assert!(rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await
        .is_none());
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: true,
            ..
        })
    ));
    assert!(rt.cancel_wait.as_ref().is_some_and(|wait| !wait.exit_ack));
    assert_eq!(cancelling.load(Ordering::SeqCst), 0);
    assert_eq!(view.input_text(), "D");
    assert!(rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await
        .is_none());
    assert!(
        cmd_rx.try_recv().is_err(),
        "second idle Ctrl+C must not Cancel again"
    );
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![shell::RestoredQueueItem {
            prompt_id: "A".into(),
            text: "a".into(),
            image_spans: Vec::new(),
        }],
    );
    assert_eq!(view.input_text(), "a\nD");
    rt.queue.queued.clear();
    rt.queue.clear_unconfirmed();
    assert!(rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await
        .is_none());
    assert_eq!(view.input_text(), "");
    assert!(cmd_rx.try_recv().is_err());
}

#[tokio::test]
async fn manual_compact_ctrl_c_restores_queued_text_and_unsaved_edits() {
    for editing in [false, true] {
        let (mut rt, mut cmd_rx) = runtime_with_mailbox();
        let (_tx, rx) = oneshot::channel();
        rt.compact_rx = Some(rx);
        rt.queue.queued = vec![wait_item("A", "a"), wait_item("B", "b")];
        let mut view = RecordingView::new();
        view.set_input(if editing { "A2" } else { "D" });
        let event = if editing {
            ctrl_c(true, Some("A"), Some("D"))
        } else {
            ctrl_c(false, None, None)
        };
        rt.dispatch_input(event, &mut view).await;
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(SessionCommand::Cancel {
                drop_queue: true,
                quiet_drop: true,
                ..
            })
        ));
        assert!(cmd_rx.try_recv().is_err());
        assert!(rt.cancel_wait.as_ref().unwrap().exit_ack);
        let rows = [("A", "a"), ("B", "b")].map(|(id, text)| shell::RestoredQueueItem {
            prompt_id: id.into(),
            text: text.into(),
            image_spans: vec![],
        });
        apply_restore_rows_from_wait(&mut rt.cancel_wait, &mut view, rows.into());
        assert_eq!(
            view.input_text(),
            if editing { "A2\nb\nD" } else { "a\nb\nD" }
        );
    }
}

#[tokio::test]
async fn ctrl_c_restore_includes_row_not_yet_in_ui() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.note_unconfirmed("A".into());
    let mut view = RecordingView::new();
    view.set_input("D");
    rt.dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: true,
            ..
        })
    ));
    assert!(!rt.queue.has_unconfirmed());
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![shell::RestoredQueueItem {
            prompt_id: "A".into(),
            text: "hidden-full".into(),
            image_spans: Vec::new(),
        }],
    );
    assert_eq!(view.input_text(), "hidden-full\nD");
}

#[tokio::test]
async fn ctrl_c_restore_omits_row_steered_before_drop() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "a"), wait_item("B", "b")];
    let mut view = RecordingView::new();
    view.set_input("D");
    rt.dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![shell::RestoredQueueItem {
            prompt_id: "A".into(),
            text: "a".into(),
            image_spans: Vec::new(),
        }],
    );
    assert_eq!(view.input_text(), "a\nD");
    assert!(!view.input_text().contains('b'));
}

#[tokio::test]
async fn ctrl_c_restore_typing_while_waiting_does_not_overwrite() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "saved-a"), wait_item("B", "B")];
    let mut view = RecordingView::new();
    view.set_input("A2");
    rt.dispatch_input(ctrl_c(true, Some("A"), Some("D")), &mut view)
        .await;
    view.set_input("A3");
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![
            shell::RestoredQueueItem {
                prompt_id: "A".into(),
                text: "saved-a".into(),
                image_spans: Vec::new(),
            },
            shell::RestoredQueueItem {
                prompt_id: "B".into(),
                text: "B".into(),
                image_spans: Vec::new(),
            },
        ],
    );
    assert_eq!(view.input_text(), "A3\nB\nD");
}

fn restored_row(id: &str, text: &str, spans: Vec<ImageSpan>) -> shell::RestoredQueueItem {
    shell::RestoredQueueItem {
        prompt_id: id.into(),
        text: text.into(),
        image_spans: spans,
    }
}

#[tokio::test]
async fn ctrl_c_restore_shifts_image_spans_per_segment() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "first"), wait_item("B", "second")];
    let first = image_span("first", 0, "first".len(), "first");
    let second = image_span("second", 0, "second".len(), "second");
    let draft = image_span("draft", 0, "draft".len(), "draft");
    let mut view = RecordingView::new();
    set_recorded_draft(&mut view, "draft", vec![draft.clone()]);
    rt.dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![
            restored_row("A", "first", vec![first.clone()]),
            restored_row("B", "second", vec![second.clone()]),
        ],
    );
    let restored = view.input_draft();
    assert_eq!(restored.text, "first\nsecond\ndraft");
    let mut shifted_second = second;
    shifted_second.start = "first\n".len();
    shifted_second.end = shifted_second.start + "second".len();
    let mut shifted_draft = draft;
    shifted_draft.start = "first\nsecond\n".len();
    shifted_draft.end = shifted_draft.start + "draft".len();
    assert_eq!(
        restored.image_spans,
        vec![first, shifted_second, shifted_draft]
    );
}

#[tokio::test]
async fn ctrl_c_restore_shifts_trimmed_leading_bytes() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    let first = image_span("first", 1, 1 + "first".len(), "first");
    let draft = image_span("draft", 0, "draft".len(), "draft");
    let mut view = RecordingView::new();
    set_recorded_draft(&mut view, "draft", vec![draft.clone()]);
    rt.dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![restored_row("A", " first", vec![first.clone()])],
    );
    let restored = view.input_draft();
    assert_eq!(restored.text, "first\ndraft");
    let mut shifted_first = first;
    shifted_first.start = 0;
    shifted_first.end = "first".len();
    let mut shifted_draft = draft;
    shifted_draft.start = "first\n".len();
    shifted_draft.end = shifted_draft.start + "draft".len();
    assert_eq!(restored.image_spans, vec![shifted_first, shifted_draft]);
}

#[tokio::test]
async fn ctrl_c_restore_edited_row_uses_composer_spans() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    let composer = image_span("composer", 0, "A2".len(), "A2");
    let stored = image_span("stored", 0, "saved-a".len(), "saved-a");
    let queued = image_span("queued", 0, "b".len(), "b");
    let stashed = image_span("stashed", 0, "D".len(), "D");
    let mut view = RecordingView::new();
    set_recorded_draft(&mut view, "A2", vec![composer.clone()]);
    rt.dispatch_input(
        InputEvent::CtrlC {
            queue_edit_aborted: true,
            editing_prompt_id: Some("A".into()),
            edit_stash: Some(ComposerDraft {
                text: "D".into(),
                image_spans: vec![stashed.clone()],
                image_counter: 0,
            }),
        },
        &mut view,
    )
    .await;
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![
            restored_row("A", "saved-a", vec![stored]),
            restored_row("B", "b", vec![queued.clone()]),
        ],
    );
    let restored = view.input_draft();
    assert_eq!(restored.text, "A2\nb\nD");
    let mut shifted_queued = queued;
    shifted_queued.start = "A2\n".len();
    shifted_queued.end = shifted_queued.start + 1;
    let mut shifted_stash = stashed;
    shifted_stash.start = "A2\nb\n".len();
    shifted_stash.end = shifted_stash.start + 1;
    assert_eq!(
        restored.image_spans,
        vec![composer, shifted_queued, shifted_stash]
    );
    assert!(restored.image_spans.iter().all(|span| span.id != "stored"));
}

#[tokio::test]
async fn ctrl_c_restore_stale_composer_keeps_current_spans() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    let snapshot = image_span("snapshot", 0, "A2".len(), "A2");
    let current = image_span("current", 0, "A3".len(), "A3");
    let stored = image_span("stored", 0, "saved-a".len(), "saved-a");
    let queued = image_span("queued", 0, "B".len(), "B");
    let stashed = image_span("stashed", 0, "D".len(), "D");
    let mut view = RecordingView::new();
    set_recorded_draft(&mut view, "A2", vec![snapshot]);
    rt.dispatch_input(
        InputEvent::CtrlC {
            queue_edit_aborted: true,
            editing_prompt_id: Some("A".into()),
            edit_stash: Some(ComposerDraft {
                text: "D".into(),
                image_spans: vec![stashed.clone()],
                image_counter: 0,
            }),
        },
        &mut view,
    )
    .await;
    set_recorded_draft(&mut view, "A3", vec![current.clone()]);
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![
            restored_row("A", "saved-a", vec![stored]),
            restored_row("B", "B", vec![queued.clone()]),
        ],
    );
    let restored = view.input_draft();
    assert_eq!(restored.text, "A3\nB\nD");
    let mut shifted_queued = queued;
    shifted_queued.start = "A3\n".len();
    shifted_queued.end = shifted_queued.start + 1;
    let mut shifted_stash = stashed;
    shifted_stash.start = "A3\nB\n".len();
    shifted_stash.end = shifted_stash.start + 1;
    assert_eq!(
        restored.image_spans,
        vec![current, shifted_queued, shifted_stash]
    );
    assert!(restored.image_spans.iter().all(|span| span.id != "stored"));
    assert!(restored
        .image_spans
        .iter()
        .all(|span| span.id != "snapshot"));
}

#[tokio::test]
async fn ctrl_c_restore_invalid_span_restores_nothing() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    let draft = image_span("draft", 0, "draft".len(), "draft");
    let bad = image_span("bad", 0, "first".len(), "nope!");
    let mut view = RecordingView::new();
    set_recorded_draft(&mut view, "draft", vec![draft.clone()]);
    rt.dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![
            restored_row("A", "first", vec![bad]),
            restored_row(
                "B",
                "second",
                vec![image_span("second", 0, "second".len(), "second")],
            ),
        ],
    );
    let restored = view.input_draft();
    assert_eq!(restored.text, "draft");
    assert_eq!(restored.image_spans, vec![draft]);
    assert!(view
        .systems
        .lock()
        .expect("systems")
        .iter()
        .any(|text| text == "image attachment state invalid"));
}

#[tokio::test]
async fn ctrl_c_restore_turn_ended_before_ack_splices_once() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let inject = event_tx.clone();
    let release_restore = Arc::new(Notify::new());
    let release_for_actor = release_restore.clone();
    tokio::spawn(async move {
        let mut delayed_restore = false;
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Cancel { respond_to, .. } if !delayed_restore => {
                    delayed_restore = true;
                    let _ = event_tx.send(SessionEvent::TurnEnded {
                        report: None,
                        prompt_id: "C".into(),
                        outcome: TurnOutcome::Cancelled,
                    });
                    let release = release_for_actor.clone();
                    tokio::spawn(async move {
                        release.notified().await;
                        let _ = respond_to.send(vec![
                            shell::RestoredQueueItem {
                                prompt_id: "A".into(),
                                text: "a".into(),
                                image_spans: Vec::new(),
                            },
                            shell::RestoredQueueItem {
                                prompt_id: "B".into(),
                                text: "b".into(),
                                image_spans: Vec::new(),
                            },
                        ]);
                    });
                }
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                other => drop(other),
            }
        }
    });
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "restore".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/restore.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    view.set_input("D");
    let input_text = view.input_text.clone();
    let input_sets = view.input_sets.clone();
    input_sets.store(0, Ordering::SeqCst);
    let turn_ended = view.turn_ended.clone();
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });

    inject
        .send(SessionEvent::PromptQueueState {
            running_prompt_id: Some("C".into()),
            running_key: None,
            queued: vec![wait_item("A", "a"), wait_item("B", "b")],
        })
        .unwrap();
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while turn_ended.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("TurnEnded must be applied before the restore oneshot");
    sleep(Duration::from_millis(50)).await;
    assert_eq!(input_text.lock().unwrap().as_deref(), Some("D"));
    assert_eq!(
        input_sets.load(Ordering::SeqCst),
        0,
        "TurnEnded must not splice"
    );

    release_restore.notify_one();
    timeout(Duration::from_secs(2), async {
        while input_sets.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the restore oneshot must splice");
    assert_eq!(input_text.lock().unwrap().as_deref(), Some("a\nb\nD"));
    sleep(Duration::from_millis(50)).await;
    assert_eq!(
        input_sets.load(Ordering::SeqCst),
        1,
        "the batch is applied once"
    );

    inject
        .send(SessionEvent::PromptQueueState {
            running_prompt_id: None,
            running_key: None,
            queued: Vec::new(),
        })
        .unwrap();
    drop(input_tx);
    let code = timeout(Duration::from_secs(2), ui).await.unwrap().unwrap();
    assert_eq!(code, 0);
}

#[tokio::test]
async fn clear_during_idle_ctrl_c_wait_enters_creating_without_splice() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let inject = event_tx.clone();
    let saw_quiet_cancel = Arc::new(Notify::new());
    let release_restore = Arc::new(Notify::new());
    let saw_for_actor = saw_quiet_cancel.clone();
    let release_for_actor = release_restore.clone();
    tokio::spawn(async move {
        let mut held_quiet = false;
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Cancel { respond_to, .. } if !held_quiet => {
                    held_quiet = true;
                    saw_for_actor.notify_one();
                    let release = release_for_actor.clone();
                    tokio::spawn(async move {
                        release.notified().await;
                        let _ = respond_to.send(vec![shell::RestoredQueueItem {
                            prompt_id: "A".into(),
                            text: "a".into(),
                            image_spans: Vec::new(),
                        }]);
                    });
                }
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                other => drop(other),
            }
        }
    });
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "restore-clear".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/restore-clear.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    view.set_input("D");
    let input_text = view.input_text.clone();
    let input_sets = view.input_sets.clone();
    input_sets.store(0, Ordering::SeqCst);
    let ui_ops = view.ui_ops.clone();
    let cancelling = view.cancelling.clone();
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });

    inject
        .send(SessionEvent::PromptQueueState {
            running_prompt_id: None,
            running_key: None,
            queued: vec![wait_item("A", "a")],
        })
        .unwrap();
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    timeout(Duration::from_secs(2), saw_quiet_cancel.notified())
        .await
        .expect("idle Ctrl+C must send the quiet cancel before /clear");
    assert_eq!(cancelling.load(Ordering::SeqCst), 0);

    input_tx.send(InputEvent::Line("/clear".into())).unwrap();
    timeout(Duration::from_secs(2), async {
        while cancelling.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("/clear must enter Cancelling before the quiet oneshot");
    assert_eq!(input_text.lock().unwrap().as_deref(), Some("D"));
    assert_eq!(input_sets.load(Ordering::SeqCst), 0);

    release_restore.notify_one();
    timeout(Duration::from_secs(2), async {
        loop {
            let ready =
                ui_ops.lock().expect("ui_ops").last().cloned() == Some(Some(UiOperation::Clearing));
            if ready {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the upgraded ack must enter Creating");
    sleep(Duration::from_millis(50)).await;
    assert_eq!(input_text.lock().unwrap().as_deref(), Some("D"));
    assert_eq!(
        input_sets.load(Ordering::SeqCst),
        0,
        "a loud /clear must not splice the quiet batch"
    );
    assert_ne!(input_text.lock().unwrap().as_deref(), Some("a\nD"));

    drop(input_tx);
    let code = timeout(Duration::from_secs(2), ui).await.unwrap().unwrap();
    assert_eq!(code, 0);
}

#[tokio::test]
async fn ctrl_c_enter_during_wait_then_idle_clears_composer() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let inject = event_tx.clone();
    let saw_cancel = Arc::new(Notify::new());
    let release_restore = Arc::new(Notify::new());
    let saw_for_actor = saw_cancel.clone();
    let release_for_actor = release_restore.clone();
    let late = Arc::new(Mutex::new(None));
    let late_for_actor = late.clone();
    let cancels = Arc::new(AtomicUsize::new(0));
    let cancels_for_actor = cancels.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    let n = cancels_for_actor.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        saw_for_actor.notify_one();
                        let release = release_for_actor.clone();
                        let late = late_for_actor.clone();
                        tokio::spawn(async move {
                            release.notified().await;
                            let (prompt_id, text) = late
                                .lock()
                                .expect("late")
                                .clone()
                                .unwrap_or_else(|| ("missing".into(), "missing".into()));
                            let _ = respond_to.send(vec![
                                shell::RestoredQueueItem {
                                    prompt_id: "A".into(),
                                    text: "a".into(),
                                    image_spans: Vec::new(),
                                },
                                shell::RestoredQueueItem {
                                    prompt_id,
                                    text,
                                    image_spans: Vec::new(),
                                },
                            ]);
                        });
                    } else {
                        let _ = respond_to.send(Vec::new());
                    }
                }
                SessionCommand::Prompt {
                    prompt_id,
                    text,
                    respond_to,
                    ..
                } => {
                    *late_for_actor.lock().expect("late") = Some((prompt_id, text));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::SkillPrompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                other => drop(other),
            }
        }
    });
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "restore-enter".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/restore-enter.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    view.set_input("D");
    let input_text = view.input_text.clone();
    let queue = view.queue.clone();
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });

    inject
        .send(SessionEvent::PromptQueueState {
            running_prompt_id: Some("C".into()),
            running_key: None,
            queued: vec![wait_item("A", "a")],
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while !queue.lock().expect("queue").busy() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("queue must be busy before Ctrl+C");

    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    timeout(Duration::from_secs(2), saw_cancel.notified())
        .await
        .expect("quiet Ctrl+C must send Cancel");

    input_tx.send(InputEvent::Line("late".into())).unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            let noted = !queue.lock().expect("queue").unconfirmed.is_empty();
            let captured = late.lock().expect("late").is_some();
            if noted && captured {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("Enter during the wait must note the prompt before the ack");
    let captured = late.lock().expect("late").clone();
    assert_eq!(
        captured.as_ref().map(|(_, text)| text.as_str()),
        Some("late")
    );

    release_restore.notify_one();
    timeout(Duration::from_secs(2), async {
        loop {
            let text = input_text.lock().expect("input_text").clone();
            let cleared = queue.lock().expect("queue").unconfirmed.is_empty();
            if text.as_deref() == Some("a\nlate\nD") && cleared {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the quiet ack must splice late and clear unconfirmed");
    let spliced = input_text.lock().expect("input_text").clone().unwrap();
    assert_eq!(spliced.matches("late").count(), 1);
    assert!(queue.lock().expect("queue").unconfirmed.is_empty());

    inject
        .send(SessionEvent::PromptQueueState {
            running_prompt_id: None,
            running_key: None,
            queued: Vec::new(),
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while queue.lock().expect("queue").busy() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("an empty queue snapshot must make the composer idle");
    assert!(queue.lock().expect("queue").unconfirmed.is_empty());

    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while input_text.lock().expect("input_text").as_deref() != Some("") {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the next idle Ctrl+C must clear the composer");
    assert_eq!(cancels.load(Ordering::SeqCst), 1, "must not Cancel again");

    drop(input_tx);
    let code = timeout(Duration::from_secs(2), ui).await.unwrap().unwrap();
    assert_eq!(code, 0);
    assert_eq!(cancels.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn queue_send_now_interrupts_only_the_current_turn() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "a"), wait_item("B", "b")];
    let mut view = RecordingView::new();
    view.set_input("D");
    for generation in [7, 8] {
        let target = TurnKey {
            prompt_id: "C".into(),
            generation,
        };
        rt.running_key = Some(target.clone());
        rt.dispatch_input(
            InputEvent::QueueSendNow {
                prompt_id: "B".into(),
                running_id: "C".into(),
            },
            &mut view,
        )
        .await;
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(SessionCommand::QueueInterrupt { prompt_id, expected_target })
                if prompt_id == "B" && expected_target == target
        ));
        assert!(cmd_rx.try_recv().is_err());
        assert_eq!(view.input_text(), "D");
        assert!(rt.cancel_wait.is_none());
    }
}

#[tokio::test]
async fn queue_send_now_ignores_missing_or_stale_running_key() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("old".into());
    rt.queue.queued = vec![wait_item("A", "a")];
    let mut view = RecordingView::new();
    for key in [
        None,
        Some(TurnKey {
            prompt_id: "new".into(),
            generation: 8,
        }),
    ] {
        rt.running_key = key;
        rt.dispatch_input(
            InputEvent::QueueSendNow {
                prompt_id: "A".into(),
                running_id: "old".into(),
            },
            &mut view,
        )
        .await;
        assert!(cmd_rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn second_ctrl_c_before_ack_exits() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("C".into());
    rt.queue.queued = vec![wait_item("A", "a")];
    let mut view = RecordingView::new();
    view.set_input("D");
    rt.dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    let Some(SessionCommand::Cancel {
        respond_to: _pending,
        ..
    }) = cmd_rx.recv().await
    else {
        panic!("first interrupt must request cancellation");
    };
    let responder = tokio::spawn(async move {
        let Some(SessionCommand::ConfirmShutdownWithReport { respond_to }) = cmd_rx.recv().await
        else {
            panic!("second interrupt must retire without waiting for another cancel");
        };
        respond_to
            .send(Ok(tools::ShutdownCleanupReport::default()))
            .unwrap();
    });
    let code = rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    responder.await.unwrap();
    assert_eq!(code, Some(1));
    apply_restore_rows_from_wait(
        &mut rt.cancel_wait,
        &mut view,
        vec![shell::RestoredQueueItem {
            prompt_id: "A".into(),
            text: "a".into(),
            image_spans: Vec::new(),
        }],
    );
    assert_eq!(view.input_text(), "D");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_ctrl_c_reaps_foreground_and_background_bash_ignoring_term() {
    check_second_ctrl_c_reaps_bash(Some(true), Some(15_000)).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_ctrl_c_waits_for_foreground_bash_without_background_delay() {
    // A second TERM-resistant command used to hide the missing foreground wait.
    check_second_ctrl_c_reaps_bash(None, Some(15_000)).await;
    check_second_ctrl_c_reaps_bash(Some(false), None).await;
}

#[cfg(unix)]
async fn check_second_ctrl_c_reaps_bash(
    background_ignores_term: Option<bool>,
    foreground_wait: Option<u64>,
) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let bash = |name: &str, wait: Option<u64>, ignore_term: bool| {
        let trap = if ignore_term { "trap '' TERM; " } else { "" };
        let mut args = serde_json::json!({
            "command": format!("{trap}echo $$ > {name}.pid; exec sleep 15"),
        });
        if let Some(wait) = wait {
            args["block_until_ms"] = wait.into();
        }
        completed_with_calls("", vec![tool_call(name, "bash", &args.to_string())])
    };
    let mut calls = Vec::new();
    if let Some(ignore_term) = background_ignores_term {
        calls.push(bash("bg", Some(0), ignore_term));
    }
    calls.push(bash("fg", foreground_wait, true));
    let (sampler, _) = scripted_handle(calls);
    let mut rt = test_runtime();
    rt.handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );
    let _events = rt.handle.subscribe().unwrap();
    let _turn = rt.handle.submit_prompt("start tasks".into()).unwrap();
    let mut pids = Vec::new();
    for name in background_ignores_term
        .map(|_| "bg")
        .into_iter()
        .chain(["fg"])
    {
        let path = cwd.join(format!("{name}.pid"));
        let pid = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(pid) = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                {
                    break pid;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("bash did not start");
        pids.push((name, pid));
    }
    rt.queue.running_prompt_id = Some("busy".into());
    let mut view = RecordingView::new();
    assert_eq!(
        rt.dispatch_input(ctrl_c(false, None, None), &mut view)
            .await,
        None
    );
    assert_eq!(
        rt.dispatch_input(ctrl_c(false, None, None), &mut view)
            .await,
        Some(1)
    );
    assert!(view.exit_warnings.lock().unwrap().is_empty());
    for (name, pid) in pids {
        // SAFETY: signal zero only checks existence of the fixture process.
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "{name} process {pid} survived exit"
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}

#[tokio::test]
async fn eof_without_cancel_ack_still_requests_shutdown_and_exits() {
    let (mut rt, mut mailbox) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("busy".into());
    let mut view = RecordingView::new();
    let code = timeout(
        Duration::from_secs(3),
        rt.dispatch_input(InputEvent::Eof, &mut view),
    )
    .await
    .expect("unresponsive actor must not trap EOF");
    assert_eq!(code, Some(0));
    assert!(matches!(
        mailbox.try_recv(),
        Ok(SessionCommand::CancelForShutdown { .. })
    ));
    assert!(matches!(
        mailbox.try_recv(),
        Ok(SessionCommand::ConfirmShutdownWithReport { .. })
    ));
    assert!(view
        .exit_warnings
        .lock()
        .unwrap()
        .iter()
        .any(|w| w.contains("timed out")));
}

#[tokio::test]
async fn ctrl_c_keep_queue_second_before_ack_exits() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    rt.queue.queued = vec![wait_item("A", "a")];
    rt.queue.running_prompt_id = None;
    let (tx, rx) = oneshot::channel();
    rt.cancel_wait = Some(CancelWait {
        rx,
        restore: None,
        exit_ack: true,
        ack_clears_unconfirmed: false,
    });
    let _keep_ack = tx;
    let code = rt
        .dispatch_input(ctrl_c(false, None, None), &mut RecordingView::new())
        .await;
    assert_eq!(code, Some(1));
}

#[tokio::test]
async fn ctrl_c_keep_queue_rewind_intercept_aborts_edit() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    let (_tx, rx) = oneshot::channel::<RewindReport>();
    rt.rewind_rx = Some(crate::session_ui::RewindOperation::Applying(rx));
    rt.queue.queued = vec![wait_item("A", "first-queued")];
    let mut view = RecordingView::new();
    view.set_input("A2");
    let code = rt
        .dispatch_input(ctrl_c(true, Some("A"), Some("D")), &mut view)
        .await;
    assert!(code.is_none());
    assert!(view
        .systems
        .lock()
        .unwrap()
        .iter()
        .any(|t| t == "rewind cannot be stopped. Wait for it to finish before continuing."));
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::QueueAbortEdit { drain: false })
    ));
    assert!(
        cmd_rx.try_recv().is_err(),
        "rewind intercept must not Cancel"
    );
    assert_eq!(view.input_text(), "D");
}

#[tokio::test]
async fn mid_turn_skill_does_not_echo_until_started() {
    let mut rt = test_runtime();
    rt.queue.running_prompt_id = Some("running".into());
    rt.skills_cache = vec![review_skill()];
    let mut view = RecordingView::new();
    let skill_echoes = view.skill_echoes.clone();

    rt.handle_line("/skills review".into(), &mut view).await;
    let dumped = skill_echoes.lock().expect("skill_echoes").clone();
    assert!(
        dumped.is_empty(),
        "queued skill must not echo_skill_user immediately: {dumped:?}"
    );

    rt.apply_prompt_lifecycle(
        &SessionEvent::PromptStarted {
            prompt_id: "skill-1".into(),
            text: "/skills review".into(),
            skill_name: Some("review".into()),
        },
        &mut view,
    );
    let dumped = skill_echoes.lock().expect("skill_echoes").clone();
    assert_eq!(
        dumped,
        vec![("skill-1".into(), "review".into(), "/skills review".into())]
    );
}

#[test]
fn authoritative_queue_state_recovers_after_ctrl_c() {
    let mut queue = PromptQueueView::default();
    queue.apply(&SessionEvent::PromptQueueState {
        running_prompt_id: Some("A".into()),
        running_key: None,
        queued: vec![
            QueuedPromptView {
                prompt_id: "B".into(),
                preview: "b".into(),
                text: "b".into(),
                kind: QueuedKind::Prompt,
                inject: false,
                leased: false,
                image_spans: Vec::new(),
            },
            QueuedPromptView {
                prompt_id: "C".into(),
                preview: "c".into(),
                text: "c".into(),
                kind: QueuedKind::Prompt,
                inject: false,
                leased: false,
                image_spans: Vec::new(),
            },
        ],
    });
    assert!(queue.busy());
    assert!(InputPolicy { turn_running: true }.can_submit());

    queue.apply(&SessionEvent::PromptQueued {
        prompt_id: "C".into(),
        preview: "ignored".into(),
    });
    queue.apply(&SessionEvent::TurnEnded {
        report: None,
        prompt_id: "B".into(),
        outcome: TurnOutcome::Cancelled,
    });
    assert_eq!(queue.queued_count(), 2);
    assert_eq!(queue.running_prompt_id.as_deref(), Some("A"));

    queue.apply(&SessionEvent::PromptQueueState {
        running_prompt_id: Some("A".into()),
        running_key: None,
        queued: vec![],
    });
    assert!(queue.busy());

    queue.apply(&SessionEvent::PromptQueueState {
        running_prompt_id: None,
        running_key: None,
        queued: vec![],
    });
    assert!(!queue.busy());
    assert!(InputPolicy {
        turn_running: false
    }
    .can_submit());
}

#[tokio::test]
async fn rewind_suffix_stays_busy_like_bare_rewind() {
    let mut rt = test_runtime();
    rt.queue.running_prompt_id = Some("busy".into());
    let mut view = RecordingView::new();
    let systems = view.systems.clone();

    for line in ["/rewind 1", "/rewind abc", "/rewind 1 extra"] {
        rt.handle_line(line.into(), &mut view).await;
    }

    assert_eq!(
        systems.lock().expect("systems").as_slice(),
        [
            "a turn or queued prompt is already pending. Wait for it to finish and try again.",
            "a turn or queued prompt is already pending. Wait for it to finish and try again.",
            "a turn or queued prompt is already pending. Wait for it to finish and try again.",
        ]
    );
    assert!(rt.pending_rewind.is_none());
    assert!(view.toasts.lock().expect("toasts").is_empty());
}

#[tokio::test]
async fn steer_slash_writes_config_and_toasts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = \"gpt-5\"\n").unwrap();

    let mut rt = test_runtime();
    rt.config_path = Some(path.clone());
    rt.queue.running_prompt_id = Some("busy".into());
    assert!(rt.queue.busy());

    let mut view = RecordingView::new();
    view.hosted = true;
    let toasts = view.toasts.clone();
    let systems = view.systems.clone();

    rt.handle_line("/steer extra".into(), &mut view).await;
    assert_eq!(rt.follow_up, FollowUpBehavior::Steer);
    assert!(
        toasts
            .lock()
            .expect("systems")
            .iter()
            .any(|text| text.contains("invalid usage for /steer") && text.contains("/steer")),
        "args must be InvalidUsage: {:?}",
        toasts.lock().expect("toasts")
    );
    assert!(
        systems.lock().expect("systems").is_empty(),
        "InvalidUsage must not enter the TUI conversation"
    );
    toasts.lock().expect("toasts").clear();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "model = \"gpt-5\"\n"
    );

    rt.handle_line("/steer".into(), &mut view).await;
    assert_eq!(rt.follow_up, FollowUpBehavior::Queue);
    assert_eq!(
        toasts.lock().expect("toasts").as_slice(),
        ["steer off · queue until turn ends"]
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("model = \"gpt-5\""), "{text}");
    assert!(text.contains("follow_up_behavior = \"queue\""), "{text}");

    rt.handle_line("/steer".into(), &mut view).await;
    assert_eq!(rt.follow_up, FollowUpBehavior::Steer);
    assert_eq!(
        toasts.lock().expect("toasts").as_slice(),
        [
            "steer off · queue until turn ends",
            "steer on · inject follow-ups mid-turn"
        ]
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("follow_up_behavior = \"steer\""), "{text}");
}

#[tokio::test]
async fn session_ui_options_threads_initial_follow_up_behavior() {
    let options = SessionUiOptions {
        resume_path: None,
        first_prompt: None,
        max_turns: None,
        wiring: test_wiring(),
        config_path: None,
        follow_up_behavior: FollowUpBehavior::Queue,
        theme: ThemePreference::Oscura,
        run_edit_cards: RunEditCards::Expanded,
        show_timestamps: ShowTimestamps::On,
        provider_catalog: None,
        endpoint_override_notice: None,
        endpoint_inputs: crate::config::ProcessEndpointInputs::default(),
        writable_roots: Vec::new(),
        worktree: crate::config::WorktreeConfig::default(),
        startup_notices: Vec::new(),
        startup_worktree_rollback: None,
    };
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.follow_up = options.follow_up_behavior;
    rt.running_key = Some(TurnKey {
        prompt_id: "running".into(),
        generation: 7,
    });
    rt.queue.running_prompt_id = Some("running".into());

    let mut view = RecordingView::new();
    rt.handle_line("later".into(), &mut view).await;
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Prompt { text, route: FollowUpRoute::Queue, .. }) if text == "later"
    ));
}

#[tokio::test]
async fn mid_turn_submit_uses_default_or_one_shot_override() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    let target = TurnKey {
        prompt_id: "running".into(),
        generation: 7,
    };
    rt.queue.running_prompt_id = Some(target.prompt_id.clone());
    rt.running_key = Some(target.clone());
    let mut view = RecordingView::new();
    assert_eq!(rt.follow_up, FollowUpBehavior::Steer);
    for behavior in [FollowUpBehavior::Steer, FollowUpBehavior::Queue] {
        rt.follow_up = behavior;
        for (event, steer) in [
            (InputEvent::QueueSubmit, false),
            (InputEvent::SteerSubmit, true),
            (
                InputEvent::ComposerSubmit(crate::ui::Submission {
                    text: "later".into(),
                    command_text: "later".into(),
                    image_spans: Vec::new(),
                }),
                behavior == FollowUpBehavior::Steer,
            ),
        ] {
            view.set_input("later");
            rt.dispatch_input(event, &mut view).await;
            let Ok(SessionCommand::Prompt { text, route, .. }) = cmd_rx.try_recv() else {
                panic!("expected a prompt");
            };
            assert_eq!(text, "later");
            let expected = if steer {
                FollowUpRoute::SteerCurrent {
                    expected_target: target.clone(),
                }
            } else {
                FollowUpRoute::Queue
            };
            assert_eq!(route, expected);
            assert_eq!(rt.follow_up, behavior);
        }
    }
}

#[tokio::test]
async fn queue_submit_when_idle_starts_a_normal_turn() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    let mut view = RecordingView::new();
    view.set_input("hello");
    rt.dispatch_input(InputEvent::QueueSubmit, &mut view).await;
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Prompt { text, route: FollowUpRoute::Queue, .. }) if text == "hello"
    ));
    assert_eq!(view.turn_begun.load(Ordering::SeqCst), 1);
    assert!(view.input_text().is_empty());
}

#[tokio::test]
async fn steer_submit_parses_input_instead_of_raw_inject() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "dummy".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/dummy.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let mut rt = test_runtime();
    rt.handle = handle;
    rt.running_key = Some(TurnKey {
        prompt_id: "running".into(),
        generation: 7,
    });
    rt.queue.running_prompt_id = Some("running".into());
    rt.skills_cache = vec![review_skill()];

    let mut view = RecordingView::new();
    view.set_input("   ");
    rt.dispatch_input(InputEvent::SteerSubmit, &mut view).await;
    assert!(
        cmd_rx.try_recv().is_err(),
        "whitespace-only SteerSubmit must not send a prompt"
    );

    view.set_input("/skills review src");
    rt.dispatch_input(InputEvent::SteerSubmit, &mut view).await;
    match cmd_rx.try_recv() {
        Ok(SessionCommand::SkillPrompt {
            name,
            original_input,
            ..
        }) => {
            assert_eq!(name, "review");
            assert_eq!(original_input, "/skills review src");
        }
        Ok(SessionCommand::Prompt { text, .. }) => {
            panic!("expected SkillPrompt, got Prompt {text}");
        }
        Ok(_) => panic!("expected SkillPrompt"),
        Err(_) => panic!("expected SkillPrompt"),
    }

    view.set_input("/skill review src");
    rt.dispatch_input(InputEvent::SteerSubmit, &mut view).await;
    match cmd_rx.try_recv() {
        Ok(SessionCommand::Prompt { text, .. }) => {
            panic!("removed /skill must not inject as prompt text: {text}");
        }
        Ok(SessionCommand::SkillPrompt { .. }) => {
            panic!("removed /skill must not start a skill turn");
        }
        Ok(_) | Err(_) => {}
    }

    view.set_input("steer-me");
    rt.dispatch_input(InputEvent::SteerSubmit, &mut view).await;
    match cmd_rx.try_recv() {
        Ok(SessionCommand::Prompt { text, route, .. }) => {
            assert_eq!(text, "steer-me");
            assert_eq!(
                route,
                FollowUpRoute::SteerCurrent {
                    expected_target: TurnKey {
                        prompt_id: "running".into(),
                        generation: 7,
                    }
                }
            );
        }
        Ok(_) => panic!("expected steered Prompt"),
        Err(_) => panic!("expected steered Prompt"),
    }
}

#[tokio::test]
async fn empty_submissions_never_send_the_queue_head() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.queued = vec![wait_item("head", "queued text")];
    let mut view = RecordingView::new();
    for (running, can_steer) in [(true, true), (true, false), (false, false)] {
        rt.queue.running_prompt_id = running.then(|| "running".into());
        rt.running_key = can_steer.then(|| TurnKey {
            prompt_id: "running".into(),
            generation: 7,
        });
        for text in ["", " \t\n "] {
            for event in [
                InputEvent::SteerSubmit,
                InputEvent::QueueSubmit,
                InputEvent::Line(text.into()),
                InputEvent::ComposerSubmit(crate::ui::Submission {
                    text: text.into(),
                    command_text: text.into(),
                    image_spans: Vec::new(),
                }),
            ] {
                view.set_input(text);
                rt.dispatch_input(event, &mut view).await;
                assert!(cmd_rx.try_recv().is_err());
            }
        }
    }
}

#[test]
fn backslash_continues_line() {
    assert_eq!(split_continuation("hello\\"), Some("hello".into()));
    assert_eq!(split_continuation("hello"), None);
}

#[tokio::test]
async fn blank_continuation_sends_rewind_retry_as_literal_prompt() {
    use crate::tui::test_support::{key, key_enter};

    let (mut rt, mut commands) = runtime_with_mailbox();
    let mut view = TuiView::headless_for_test(84, 24);
    view.handle_crossterm(key('\\'));
    assert_eq!(view.handle_crossterm(key_enter()), None);
    for ch in "/rewind retry".chars() {
        view.handle_crossterm(key(ch));
    }
    view.draw().unwrap();
    assert!(view.test_backend().to_string().contains("Enter send"));
    let input = view.handle_crossterm(key_enter()).unwrap();
    rt.dispatch_input(input, &mut view).await;
    assert!(matches!(
        commands.try_recv(),
        Ok(SessionCommand::Prompt { text, .. }) if text == "\n/rewind retry"
    ));
    assert!(rt.rewind_rx.is_none());
}

#[tokio::test]
async fn yes_sets_bypass_immediately() {
    let (p, _asks) = InteractivePermission::pair();
    assert!(!p.bypass());
    p.set_bypass(true);
    assert!(p.bypass());
}

#[tokio::test]
async fn permission_ctrl_c_is_cancelled_not_deny() {
    let (p, mut asks) = InteractivePermission::pair();
    let request = tokio::spawn({
        let p = p.clone();
        async move { p.request("write_file", "diff", None).await }
    });
    let ask = asks.recv().await.unwrap();
    ask.cancel();
    assert_eq!(request.await.unwrap(), PermissionDecision::Cancelled);
}

#[tokio::test]
async fn permission_ask_is_serviced_while_turn_is_running() {
    let (permission, asks_rx) = InteractivePermission::pair();
    let hit = Arc::new(tokio::sync::Notify::new());
    let wrapped = Arc::new(NotifyOnRequest {
        inner: permission.clone(),
        hit: hit.clone(),
    });
    let (handle, workspace) = spawn_scripted(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "write_file",
                    r#"{"file_path":"created.txt","content":"secret"}"#,
                )],
            ),
            completed_with_calls(
                "",
                vec![tool_call(
                    "c2",
                    "write_file",
                    r#"{"file_path":"second.txt","content":"still allowed"}"#,
                )],
            ),
            completed_text("done"),
        ],
        wrapped,
    )
    .await;
    let cwd = workspace.path();
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = input_event_channel();

    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission.clone(),
        asks_rx,
        input_rx,
        Some("write it".into()),
        test_sampler_config(),
        test_wiring(),
    ));

    timeout(Duration::from_secs(2), hit.notified())
        .await
        .expect("permission request should start");
    wait_fork_cond(
        || permission.presented_prompt().is_some(),
        "presented permission",
    )
    .await;
    input_tx.send(permission.capture_line("n")).unwrap();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();

    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
    assert!(!cwd.join("created.txt").exists());
}

#[tokio::test]
async fn permission_a_grants_path_and_allows() {
    let (permission, asks_rx) = InteractivePermission::pair();
    let hit = Arc::new(tokio::sync::Notify::new());
    let wrapped = Arc::new(NotifyOnRequest {
        inner: permission.clone(),
        hit: hit.clone(),
    });
    let (handle, workspace) = spawn_scripted(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "write_file",
                    r#"{"file_path":"created.txt","content":"secret"}"#,
                )],
            ),
            completed_text("done"),
        ],
        wrapped,
    )
    .await;
    let cwd = workspace.path();
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = input_event_channel();

    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission.clone(),
        asks_rx,
        input_rx,
        Some("write it".into()),
        test_sampler_config(),
        test_wiring(),
    ));

    timeout(Duration::from_secs(2), hit.notified())
        .await
        .expect("permission request should start");
    wait_fork_cond(
        || permission.presented_prompt().is_some(),
        "presented permission",
    )
    .await;
    input_tx.send(permission.capture_line("a")).unwrap();
    timeout(Duration::from_secs(2), async {
        while !cwd.join("created.txt").exists() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("approved write should finish before exit");
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();

    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
    assert!(cwd.join("created.txt").exists());
    let dest = cwd
        .join("created.txt")
        .canonicalize()
        .unwrap_or_else(|_| cwd.join("created.txt"));
    assert!(permission.is_granted(&PermissionGrant::Path {
        tool: "write_file".into(),
        path: dest.to_string_lossy().into_owned(),
    }));
}

#[tokio::test]
async fn permission_w_keeps_request_pending_and_slash_always_approve_enables_bypass() {
    let (permission, asks_rx) = InteractivePermission::pair();
    let hit = Arc::new(tokio::sync::Notify::new());
    let wrapped = Arc::new(NotifyOnRequest {
        inner: permission.clone(),
        hit: hit.clone(),
    });
    let (handle, workspace) = spawn_scripted(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "write_file",
                    r#"{"file_path":"created.txt","content":"secret"}"#,
                )],
            ),
            completed_with_calls(
                "",
                vec![tool_call(
                    "c2",
                    "write_file",
                    r#"{"file_path":"second.txt","content":"still allowed"}"#,
                )],
            ),
            completed_text("done"),
        ],
        wrapped,
    )
    .await;
    let cwd = workspace.path();
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = input_event_channel();

    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission.clone(),
        asks_rx,
        input_rx,
        Some("write it".into()),
        test_sampler_config(),
        test_wiring(),
    ));

    timeout(Duration::from_secs(2), hit.notified())
        .await
        .expect("permission request should start");
    wait_fork_cond(
        || permission.presented_prompt().is_some(),
        "presented permission",
    )
    .await;
    // Old `w` leaves the request pending and does not turn on bypass.
    input_tx.send(permission.capture_line("w")).unwrap();
    sleep(Duration::from_millis(60)).await;
    assert!(!permission.bypass());
    assert!(!cwd.join("created.txt").exists());
    assert!(permission.presented_prompt().is_some());

    // Approve first call once with `y`, deny second call with `n` to end turn,
    // then enable bypass cleanly via `/permissions always-approve`.
    input_tx.send(permission.capture_line("y")).unwrap();
    timeout(Duration::from_secs(2), async {
        while !cwd.join("created.txt").exists() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("y allows current call");
    wait_fork_cond(
        || permission.presented_prompt().is_some(),
        "second permission ask",
    )
    .await;
    input_tx.send(permission.capture_line("n")).unwrap();
    input_tx
        .send(InputEvent::Line("/permissions always-approve".into()))
        .unwrap();
    wait_fork_cond(
        || permission.bypass(),
        "bypass enabled via /permissions always-approve",
    )
    .await;
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();

    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
    assert!(cwd.join("created.txt").exists());
    assert!(!cwd.join("second.txt").exists());
    assert!(permission.bypass());
}

#[tokio::test]
async fn slash_clear_during_turn_does_not_block_second_ctrl_c() {
    let (_open_tx, open_rx) = oneshot::channel::<()>();
    let handle = spawn_latched_handle(open_rx);
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();

    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        Some("hi".into()),
        test_sampler_config(),
        test_wiring(),
    ));

    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::Line("/clear".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();

    let code = timeout(Duration::from_secs(3), ui)
        .await
        .expect("/clear must not block the loop; second Ctrl-C should exit")
        .expect("ui task");
    assert_eq!(code, 1);
}

#[tokio::test]
async fn slash_exit_during_turn_does_not_block_second_ctrl_c() {
    let (_open_tx, open_rx) = oneshot::channel::<()>();
    let handle = spawn_latched_handle(open_rx);
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();

    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        Some("hi".into()),
        test_sampler_config(),
        test_wiring(),
    ));

    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();

    let code = timeout(Duration::from_secs(3), ui)
        .await
        .expect("/exit must not block the loop; second Ctrl-C should exit")
        .expect("ui task");
    assert_eq!(code, 1);
}

#[tokio::test]
async fn clear_and_exit_wait_for_cancel_ack() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let handle = spawn_latched_handle(open_rx);
    let create_called = Arc::new(AtomicBool::new(false));
    let flag = create_called.clone();
    let mut clear_fut = std::pin::pin!(handle_clear(&handle, true, move || {
        flag.store(true, Ordering::SeqCst);
        async { Ok(dummy_handle()) }
    }));

    tokio::select! {
        _ = &mut clear_fut => panic!("handle_clear finished before latch opened"),
        _ = sleep(Duration::from_millis(50)) => {}
    }
    assert!(!create_called.load(Ordering::SeqCst));

    let _ = open_tx.send(());
    timeout(Duration::from_secs(2), clear_fut)
        .await
        .expect("handle_clear should finish after latch")
        .expect("create_new should succeed");

    let (open_tx, open_rx) = oneshot::channel::<()>();
    let handle = spawn_latched_handle(open_rx);
    let mut exit_fut = std::pin::pin!(handle_exit(&handle, true));
    tokio::select! {
        _ = &mut exit_fut => panic!("handle_exit finished before latch opened"),
        _ = sleep(Duration::from_millis(50)) => {}
    }
    let _ = open_tx.send(());
    timeout(Duration::from_secs(2), exit_fut)
        .await
        .expect("handle_exit should finish after latch");
}

#[tokio::test]
async fn clear_creation_failure_keeps_old_session_alive() {
    let (handle, _workspace) = spawn_scripted(
        vec![completed_text("still alive")],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;

    let err = handle_clear(&handle, false, || async {
        Err(HostError::Resume("injected failure".into()))
    })
    .await;
    assert!(err.is_err());

    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "after-clear-fail".into(),
        text: "hello".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    let outcome = timeout(Duration::from_secs(2), rx)
        .await
        .expect("old handle should still accept Prompt")
        .expect("prompt reply");
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "still alive".into()
        }
    );
}

struct DenyChildResolver;

#[async_trait::async_trait]
impl shell::ChildConfigResolver for DenyChildResolver {
    async fn resolve(
        &self,
        _saved: &shell::PersistedChildConfig,
    ) -> Result<shell::ChildSessionConfig, shell::ReloadConfigError> {
        Err(shell::ReloadConfigError::ConfigChanged)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clear_failure_keeps_subagent_spawn_alive() {
    let dir = tempfile::tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("parent-ok", Vec::<ToolCall>::new()),
        }],
    }]);
    let plans = Arc::new(Mutex::new(std::collections::VecDeque::from(vec![vec![
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("child-ok", Vec::<ToolCall>::new()),
        }]),
    ]])));
    let wiring = test_wiring()
        .with_file_op_lock(tools::FileOpLock::new())
        .with_child_config_resolver(Arc::new(DenyChildResolver))
        .with_child_sampler_factory(move |_config| {
            let plan = plans.lock().expect("plans").pop_front().unwrap_or_else(|| {
                vec![ScriptedResponse::Events(vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("child-ok", Vec::<ToolCall>::new()),
                }])]
            });
            scripted_handle(plan).0
        })
        .with_sampler_override(sampler);
    let handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::deny_by_default()),
        None,
        None,
        wiring,
    )
    .await
    .expect("session");
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "open-checkpoint".into(),
        text: "hold the checkpoint".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
    });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("checkpoint");
    let err = handle_clear(&handle, false, || async {
        Err(HostError::Resume("injected failure".into()))
    })
    .await;
    assert!(err.is_err());
    let control = handle.agent_control().expect("manager");
    let spawned = control
        .spawn_agent(
            "still_alive",
            "still-alive".into(),
            None,
            Some(tools::ForkTurns::None),
            None,
            None,
            None,
            "call-still-alive",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await;
    assert!(
        !matches!(spawned, Err(tools::SubagentError::ShuttingDown)),
        "{spawned:?}"
    );
    spawned.expect("old manager still accepts spawn");
    release.notify_waiters();
    let _ = timeout(Duration::from_secs(3), rx).await;
}

#[test]
fn resume_without_print_still_resolves_resume_path() {
    let latest = Some(PathBuf::from("/tmp/sess.jsonl"));
    assert_eq!(resolve_resume_path(true, latest.clone()).unwrap(), latest);
}

#[tokio::test]
async fn session_actor_death_exits_nonzero() {
    let handle = dummy_handle();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (_input_tx, input_rx) = input_event_channel();
    let code = timeout(
        Duration::from_secs(2),
        run_session_loop(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            test_sampler_config(),
            test_wiring(),
        ),
    )
    .await
    .expect("ui should finish after actor death");
    assert_eq!(code, 1);
}

#[tokio::test]
async fn reasoning_delta_does_not_change_final_text() {
    let (handle, _workspace) = spawn_scripted(
        vec![ScriptedResponse::Events(vec![
            SamplingEvent::ReasoningDelta {
                request_id: String::new(),
                text: "secret-thought".into(),
            },
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "Hi".into(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("Hi", vec![]),
            },
        ])],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        Some("think".into()),
        test_sampler_config(),
        test_wiring(),
    ));
    sleep(Duration::from_millis(100)).await;
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn slash_help_then_exit_returns_zero() {
    let dir = tempfile::tempdir().unwrap();
    let (_id, path) = chat::create_session_file(dir.path()).unwrap();
    drop(
        ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap(),
    );
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    input_tx.send(InputEvent::Line("/help".into())).unwrap();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(
        Duration::from_secs(5),
        run_session_ui_with_input(
            dir.path().to_path_buf(),
            test_sampler_config(),
            permission,
            asks_rx,
            Some(path),
            None,
            Some(input_rx),
            test_wiring(),
        ),
    )
    .await
    .expect("ui should finish");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn slash_permissions_sets_modes_idempotently_and_rejects_removed_commands() {
    let (handle, _cwd) = spawn_scripted(
        vec![completed_text("ok")],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let systems = view.systems.clone();
    let toasts = view.toasts.clone();
    let turn_begun = view.turn_begun.clone();
    let ui_permission = permission.clone();
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            ui_permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });

    input_tx
        .send(InputEvent::Line("/permissions always-approve".into()))
        .unwrap();
    wait_for_recorded(
        &systems,
        "\u{26A0} Always-approve ON: all tool actions auto-run",
    )
    .await;
    assert!(permission.bypass() && !permission.accept_edits() && !permission.auto_approve());

    input_tx
        .send(InputEvent::Line("/permissions auto".into()))
        .unwrap();
    wait_for_recorded(
        &systems,
        "Permission: auto · using main model (/model --small <model>)",
    )
    .await;
    assert!(!permission.bypass() && !permission.accept_edits() && permission.auto_approve());

    input_tx
        .send(InputEvent::Line("/permissions auto".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            let count = systems
                .lock()
                .expect("systems")
                .iter()
                .filter(|s| {
                    s.as_str() == "Permission: auto · using main model (/model --small <model>)"
                })
                .count();
            if count >= 2 {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("idempotent /permissions auto notice");
    assert!(!permission.bypass() && !permission.accept_edits() && permission.auto_approve());

    input_tx
        .send(InputEvent::Line("/permissions accept-edits".into()))
        .unwrap();
    wait_for_recorded(&systems, "\u{26A0} Accept-edits ON: file edits auto-run").await;
    assert!(!permission.bypass() && permission.accept_edits() && !permission.auto_approve());

    input_tx
        .send(InputEvent::Line("/permissions default".into()))
        .unwrap();
    wait_for_recorded(&systems, "\u{2713} Permission mode: Default").await;
    assert!(!permission.bypass() && !permission.accept_edits() && !permission.auto_approve());

    input_tx
        .send(InputEvent::Line("/permissions".into()))
        .unwrap();
    wait_for_recorded(&systems, "› default — Ask before edits and commands").await;
    wait_for_recorded(&systems, "  accept-edits — Auto-approve file edits").await;
    wait_for_recorded(
        &systems,
        "  auto — Allow safe actions, review others with AI",
    )
    .await;
    wait_for_recorded(&systems, "  always-approve — Skip all permission prompts").await;

    for removed in ["/auto", "/accept-edits", "/always-approve"] {
        input_tx.send(InputEvent::Line(removed.into())).unwrap();
        wait_for_recorded(
            &systems,
            &format!("unknown command: {removed}. Run /help to see available commands."),
        )
        .await;
    }
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();

    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("permissions command sequence should finish")
        .expect("ui task");
    assert_eq!(code, 0);
    assert!(!permission.bypass() && !permission.accept_edits() && !permission.auto_approve());
    assert_eq!(turn_begun.load(Ordering::SeqCst), 0);
    assert!(
        toasts.lock().expect("toasts").is_empty(),
        "NullView path must not toast"
    );
}

#[tokio::test]
async fn permissions_command_respects_untrusted_workspace_effective_mode() {
    for configured in [
        shell::PermissionMode::Default,
        shell::PermissionMode::Bypass,
    ] {
        check_untrusted_permissions(configured).await;
    }
}

async fn check_untrusted_permissions(configured: shell::PermissionMode) {
    struct FixedUntrustedSource;
    #[async_trait::async_trait]
    impl shell::WorkspaceTrustSource for FixedUntrustedSource {
        async fn resolve(&self, _workspace: &protocol::WorkspaceIdentity) -> shell::WorkspaceTrust {
            shell::WorkspaceTrust::Untrusted
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let (sampler, _probe) = scripted_handle(vec![]);
    let (permission, asks_rx) = InteractivePermission::pair();
    permission.set_bypass(configured == shell::PermissionMode::Bypass);
    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: cwd.join("sessions"),
        })
        .with_permission_mode(configured)
        .with_restore_persisted_permission_mode(false)
        .with_workspace_trust_source(Arc::new(FixedUntrustedSource))
        .with_sampler_override(sampler);
    let handle = AgentHost::new_session(
        cwd.clone(),
        test_sampler_config(),
        permission.clone(),
        None,
        wiring.clone(),
    )
    .await
    .unwrap();
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = input_event_channel();
    let tui = Arc::new(Mutex::new(TuiView::headless_for_test(100, 30)));
    let ui = {
        let tui = Arc::clone(&tui);
        tokio::spawn(async move {
            let mut view = SharedTuiView(tui);
            run_session_loop_with_factory(
                handle,
                events,
                permission,
                asks_rx,
                input_rx,
                None,
                None,
                test_sampler_config(),
                wiring,
                hanging_factory(Arc::new(AtomicUsize::new(0))),
                &mut view,
            )
            .await
        })
    };

    input_tx
        .send(InputEvent::Line("/permissions".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            let open_current = tui
                .lock()
                .unwrap()
                .overlays
                .permissions
                .as_ref()
                .map(|state| state.current);
            if open_current == Some(shell::PermissionMode::Default) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("untrusted workspace /permissions must open OverlayOpen::Permissions with Default");

    {
        let mut guard = tui.lock().unwrap();
        let _ = guard.draw();
        let rendered = guard.test_backend().to_string();
        assert!(
            rendered.contains("✓ default") && !rendered.contains("✓ always-approve"),
            "untrusted workspace card must mark default, not always-approve:\n{rendered}"
        );
        assert_eq!(
            rendered.matches("Limited by workspace trust").count(),
            3,
            "{rendered}"
        );
        assert!(!rendered.contains("Skip all permission prompts"));
        assert_eq!(
            rendered.contains("· always-approve"),
            configured == shell::PermissionMode::Bypass
        );
    }

    input_tx
        .send(InputEvent::Line("/permissions always-approve".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            let done = {
                let guard = tui.lock().unwrap();
                guard.overlays.permissions.is_none()
                    && guard.toast.as_ref().is_some_and(|t| {
                        t.text == "always-approve selected · default active (untrusted workspace)"
                    })
            };
            if done {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect(
        "untrusted /permissions always-approve must report Default instead of Always-approve ON",
    );

    {
        let mut guard = tui.lock().unwrap();
        let _ = guard.draw();
        let rendered = guard.test_backend().to_string();
        assert!(
            !rendered.contains("Always-approve ON"),
            "untrusted workspace must not render Always-approve ON:\n{rendered}"
        );
    }

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("untrusted permissions test should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn shift_tab_closes_open_permissions_card() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.toml");
    std::fs::write(&config_file, "model = \"gpt-5\"\n").unwrap();
    let mut rt = runtime_at(config_file.as_path());
    let mut view = TuiView::headless_for_test(100, 30);

    rt.dispatch_input(InputEvent::Line("/permissions".into()), &mut view)
        .await;
    assert!(view.overlay_open(OverlayKind::Permissions));
    view.draw().unwrap();
    let open_screen = view.test_backend().to_string();
    assert!(
        open_screen.contains("✓ default"),
        "expected open permissions card marker:\n{open_screen}"
    );

    rt.dispatch_input(InputEvent::CyclePermission, &mut view)
        .await;
    assert!(!view.overlay_open(OverlayKind::Permissions));
    view.draw().unwrap();
    let closed_screen = view.test_backend().to_string();
    assert!(
        !closed_screen.contains("✓ default")
            && !closed_screen.contains("Ask before edits and commands"),
        "Shift+Tab must close open permissions card:\n{closed_screen}"
    );
}

#[tokio::test]
async fn shift_tab_first_step_enables_accept_edits() {
    let dir = tempfile::tempdir().unwrap();
    let (_id, path) = chat::create_session_file(dir.path()).unwrap();
    drop(
        ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap(),
    );
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    input_tx.send(InputEvent::CyclePermission).unwrap();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(
        Duration::from_secs(5),
        run_session_ui_with_input(
            dir.path().to_path_buf(),
            test_sampler_config(),
            permission.clone(),
            asks_rx,
            Some(path),
            None,
            Some(input_rx),
            test_wiring(),
        ),
    )
    .await
    .expect("ui should finish");
    assert_eq!(code, 0);
    assert!(!permission.bypass());
    assert!(permission.accept_edits());
}

#[tokio::test]
async fn shift_tab_cycles_default_accept_edits_always_approve() {
    let dir = tempfile::tempdir().unwrap();
    let (_id, path) = chat::create_session_file(dir.path()).unwrap();
    drop(
        ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap(),
    );
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    input_tx.send(InputEvent::CyclePermission).unwrap();
    input_tx.send(InputEvent::CyclePermission).unwrap();
    input_tx.send(InputEvent::CyclePermission).unwrap();
    input_tx.send(InputEvent::CyclePermission).unwrap();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(
        Duration::from_secs(5),
        run_session_ui_with_input(
            dir.path().to_path_buf(),
            test_sampler_config(),
            permission.clone(),
            asks_rx,
            Some(path),
            None,
            Some(input_rx),
            test_wiring(),
        ),
    )
    .await
    .expect("ui should finish");
    assert_eq!(code, 0);
    assert!(!permission.bypass());
    assert!(!permission.accept_edits());
    assert!(!permission.auto_approve());
}

#[tokio::test]
async fn shift_tab_cycle_notices_land_on_each_mode() {
    let (handle, _cwd) = spawn_scripted(
        vec![completed_text("ok")],
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .await;
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, toasts, _overlay) = spawn_recording_ui(handle, factory, None).await;

    input_tx.send(InputEvent::CyclePermission).unwrap();
    wait_for_recorded(&systems, "\u{26A0} Accept-edits ON: file edits auto-run").await;
    input_tx.send(InputEvent::CyclePermission).unwrap();
    wait_for_recorded(
        &systems,
        "Permission: auto · using main model (/model --small <model>)",
    )
    .await;
    input_tx.send(InputEvent::CyclePermission).unwrap();
    wait_for_recorded(
        &systems,
        "\u{26A0} Always-approve ON: all tool actions auto-run",
    )
    .await;
    input_tx.send(InputEvent::CyclePermission).unwrap();
    wait_for_recorded(&systems, "\u{2713} Permission mode: Default").await;
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();

    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("permission cycle should finish")
        .expect("ui task");
    assert_eq!(code, 0);
    assert!(
        toasts.lock().expect("toasts").is_empty(),
        "NullView dump path must not toast"
    );
}

#[tokio::test]
async fn session_ui_new_session_receives_resume_path() {
    let dir = tempfile::tempdir().unwrap();
    let (id, path) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(path.clone(), "old-sys".into())
        .await
        .unwrap();
    chat.push_user_message("remember me".into()).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);

    let h = AgentHost::new_session(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(path),
        test_wiring(),
    )
    .await
    .unwrap();
    assert_eq!(h.session_id(), id);
    let jsonl = std::fs::read_to_string(h.session_path()).unwrap();
    assert!(jsonl.contains("remember me"));
    assert!(!jsonl.lines().next().unwrap().contains("old-sys"));
}

#[tokio::test]
async fn resume_picker_opens_for_a_workspace_with_no_history() {
    let dir = tempfile::tempdir().unwrap();
    let (_, current) = chat::create_session_file(dir.path()).unwrap();
    let mut rt = runtime_at(&current);
    rt.handle = spawn_idle_handle_at(current.clone());
    let mut view = crate::tui::TuiView::headless_for_test(80, 24);

    assert!(open_session_picker(&mut rt, &mut view));
    pump_resume_events(&mut rt, &mut view, true).await;

    assert!(view.overlay_open(OverlayKind::Resume));
}

#[tokio::test]
async fn session_operation_failures_use_toasts_in_the_tui() {
    let dir = tempfile::tempdir().unwrap();
    let not_a_directory = dir.path().join("file");
    std::fs::write(&not_a_directory, "").unwrap();
    let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    view.hosted = true;
    let bad_current = not_a_directory.join("current.jsonl");
    let mut bad_rt = runtime_at(&bad_current);
    bad_rt.handle = spawn_idle_handle_at(bad_current);
    assert!(open_session_picker(&mut bad_rt, &mut view));
    pump_resume_events(&mut bad_rt, &mut view, true).await;

    let mut rt = test_runtime();
    let (_, current) = chat::create_session_file(dir.path()).unwrap();
    rt.handle = AgentHost::new_session(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(current),
        test_wiring(),
    )
    .await
    .unwrap();
    let (_reload, rx) = oneshot::channel();
    rt.reload_rx = Some(rx);
    rt.dispatch_input(
        InputEvent::ResumeSession(dir.path().join("other.jsonl")),
        &mut view,
    )
    .await;
    rt.reload_rx = None;
    rt.dispatch_input(InputEvent::Line("/fork".into()), &mut view)
        .await;

    assert_eq!(*view.systems.lock().unwrap(), Vec::<String>::new());
    let toasts = view.toasts.lock().unwrap();
    assert!(toasts.iter().any(|toast| toast.contains("session history")));
    assert!(toasts
        .iter()
        .any(|toast| toast.contains("reload is running")));
    assert!(toasts
        .iter()
        .any(|toast| toast == "cannot fork an empty session. Send a prompt before forking."));
}

#[tokio::test]
async fn resume_picker_entries_exclude_current_and_use_first_user_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let (_, current) = chat::create_session_file(dir.path()).unwrap();
    let (_, previous) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(previous.clone(), "old-sys".into())
        .await
        .unwrap();
    chat.push_user_message("  investigate   picker\nlayout  ".into())
        .await
        .unwrap();
    drop(chat);

    let entries = resume_picker_entries(&current).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, previous);
    assert_eq!(entries[0].title, "investigate picker layout");
    assert_eq!(entries[0].detail, "just now");
    assert_eq!(
        entries[0].id.as_deref(),
        previous.file_stem().and_then(|s| s.to_str())
    );

    let mut rt = runtime_at(&current);
    rt.handle = spawn_idle_handle_at(current.clone());
    let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    view.hosted = true;
    assert!(open_session_picker(&mut rt, &mut view));
    pump_resume_events(&mut rt, &mut view, true).await;
    let opened = view.session_pickers.lock().expect("session_pickers");
    assert_eq!(opened.as_slice(), &[Some(entries)]);
}

#[tokio::test]
async fn resume_picker_entries_hide_sessions_without_user_turns() {
    let dir = tempfile::tempdir().unwrap();
    let (_, current) = chat::create_session_file(dir.path()).unwrap();
    let (_, empty) = chat::create_session_file(dir.path()).unwrap();
    let (_, previous) = chat::create_session_file(dir.path()).unwrap();
    drop(
        ChatStateHandle::spawn(empty.clone(), "sys".into())
            .await
            .unwrap(),
    );
    let chat = ChatStateHandle::spawn(previous.clone(), "old-sys".into())
        .await
        .unwrap();
    chat.push_user_message("keep this".into()).await.unwrap();
    drop(chat);

    let entries = resume_picker_entries(&current).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, previous);
    assert_eq!(entries[0].title, "keep this");
    assert_eq!(entries[0].detail, "just now");

    let mut rt = runtime_at(&empty);
    rt.handle = spawn_idle_handle_at(empty.clone());
    let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    view.hosted = true;
    assert!(open_session_picker(&mut rt, &mut view));
    pump_resume_events(&mut rt, &mut view, true).await;
    let opened = view.session_pickers.lock().expect("session_pickers");
    assert_eq!(opened.len(), 1);
    let listed = opened[0].as_ref().expect("picker opened");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].path, previous);
}

#[tokio::test]
async fn resume_picker_delete_listed_session_unlinks_and_refreshes() {
    let dir = tempfile::tempdir().unwrap();
    let (_, current) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(current.clone(), "sys".into())
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let (_, listed) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(listed.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("delete me".into()).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let (_, keep) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(keep.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("keep me".into()).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);

    let handle = spawn_idle_handle_at(current.clone());
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let pickers = view.session_pickers.clone();
    let systems = view.systems.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });
    input_tx
        .send(InputEvent::DeleteListedSession(listed.clone()))
        .unwrap();
    let last = timeout(Duration::from_secs(2), async {
        loop {
            let last = pickers
                .lock()
                .expect("session_pickers")
                .last()
                .and_then(|entries| entries.clone());
            if !listed.exists()
                && last
                    .as_ref()
                    .is_some_and(|entries| entries.len() == 1 && entries[0].path == keep)
            {
                return last.expect("picker refreshed");
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("listed session should be unlinked and picker refreshed");
    assert!(keep.exists(), "unrelated session must stay");
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].path, keep);
    assert!(systems
        .lock()
        .expect("systems")
        .iter()
        .any(|line| line == "session deleted"));
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

async fn seed_listed_history(dir: &std::path::Path, text: &str) -> PathBuf {
    let (_, path) = chat::create_session_file(dir).unwrap();
    let writer = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    writer.push_user_message(text.into()).await.unwrap();
    writer.shutdown_history().await.unwrap();
    path
}

#[tokio::test]
async fn resume_picker_refreshes_when_another_window_already_deleted_the_selection() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed_listed_history(dir.path(), "shared history").await;
    let mut first = test_runtime();
    let mut second = test_runtime();
    first.handle = spawn_idle_handle_at(dir.path().join("first.jsonl"));
    second.handle = spawn_idle_handle_at(dir.path().join("second.jsonl"));
    let mut first_view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    let mut second_view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    second_view.hosted = true;
    first
        .dispatch_input(InputEvent::Line("/resume".into()), &mut first_view)
        .await;
    pump_resume_events(&mut first, &mut first_view, false).await;
    second
        .dispatch_input(InputEvent::Line("/resume".into()), &mut second_view)
        .await;
    pump_resume_events(&mut second, &mut second_view, true).await;
    assert_eq!(
        second_view.session_pickers.lock().unwrap()[0]
            .as_ref()
            .unwrap()[0]
            .path,
        path
    );

    first
        .dispatch_input(
            InputEvent::DeleteListedSession(path.clone()),
            &mut first_view,
        )
        .await;
    assert!(!path.exists());
    second
        .dispatch_input(InputEvent::DeleteListedSession(path), &mut second_view)
        .await;
    pump_resume_events(&mut second, &mut second_view, true).await;

    assert!(second_view.overlay_open(OverlayKind::Resume));
    assert_eq!(
        second_view.session_pickers.lock().unwrap().last(),
        Some(&Some(vec![]))
    );
    assert!(!second_view
        .toast_kinds
        .lock()
        .unwrap()
        .contains(&ToastKind::Danger));
}

#[tokio::test]
async fn resume_picker_recovers_deletion_when_the_history_file_is_already_gone() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed_listed_history(dir.path(), "delete this history").await;
    let kept = seed_listed_history(dir.path(), "keep this history").await;
    let kept_contents = std::fs::read(&kept).unwrap();
    let images = chat::image_dir_for(&path);
    if images.is_dir() {
        std::fs::remove_dir(&images).unwrap();
    }
    std::fs::write(&images, "a file where deletion expects a directory").unwrap();
    let mut window = test_runtime();
    window.handle = spawn_idle_handle_at(dir.path().join("first.jsonl"));
    window
        .dispatch_input(
            InputEvent::DeleteListedSession(path.clone()),
            &mut RecordingView::new(),
        )
        .await;
    assert!(!path.exists());
    assert!(chat::session_deletion_pending(&path));
    std::fs::remove_file(&images).unwrap();
    std::fs::create_dir(&images).unwrap();
    std::fs::write(images.join("leftover.png"), "fixture").unwrap();
    drop(window);

    let mut reopened = test_runtime();
    reopened.handle = spawn_idle_handle_at(dir.path().join("second.jsonl"));
    let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    reopened
        .dispatch_input(InputEvent::Line("/resume".into()), &mut view)
        .await;
    pump_resume_events(&mut reopened, &mut view, true).await;
    assert!(view.overlay_open(OverlayKind::Resume));
    assert!(!chat::session_deletion_pending(&path));
    assert!(!images.exists());
    assert_eq!(std::fs::read(&kept).unwrap(), kept_contents);
    let lists = view.session_pickers.lock().unwrap();
    let visible = lists.last().unwrap().as_ref().unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].path, kept);
}

#[cfg(unix)]
#[tokio::test]
async fn resume_picker_cannot_delete_with_an_active_root_or_descendant_writer() {
    let dir = tempfile::tempdir().unwrap();
    let (_, current) = chat::create_session_file(dir.path()).unwrap();
    let (listed_id, listed) = chat::create_session_file(dir.path()).unwrap();
    let writer = ChatStateHandle::spawn(listed.clone(), "sys".into())
        .await
        .unwrap();
    writer
        .push_user_message("keep this history".into())
        .await
        .unwrap();
    let child_dir = dir.path().join("subagents").join(listed_id);
    std::fs::create_dir_all(&child_dir).unwrap();
    let (_, child) = chat::create_session_file(&child_dir).unwrap();

    let mut rt = test_runtime();
    rt.handle = spawn_idle_handle_at(current.clone());
    let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    view.hosted = true;
    assert!(open_session_picker(&mut rt, &mut view));
    pump_resume_events(&mut rt, &mut view, true).await;

    let deletion = InputEvent::DeleteListedSession(listed.clone());
    rt.dispatch_input(deletion, &mut view).await;
    assert!(listed.is_file() && child.is_file());
    assert!(!listed.with_extension("jsonl.delete-intent").exists());
    assert!(view.overlay_open(OverlayKind::Resume));

    writer.shutdown_history().await.unwrap();
    let child_lease = chat::SessionWriteLease::acquire(&child).unwrap();
    rt.dispatch_input(InputEvent::DeleteListedSession(listed.clone()), &mut view)
        .await;
    assert!(listed.is_file() && child.is_file());
    assert!(!listed.with_extension("jsonl.delete-intent").exists());
    assert!(view.overlay_open(OverlayKind::Resume));
    assert!(view.systems.lock().unwrap().is_empty());
    assert_eq!(
        view.toasts
            .lock()
            .unwrap()
            .iter()
            .filter(|text| text.contains("in use"))
            .count(),
        2
    );

    drop(child_lease);
    rt.dispatch_input(InputEvent::DeleteListedSession(listed.clone()), &mut view)
        .await;
    assert!(!listed.exists() && !child.exists());
    assert!(view.overlay_open(OverlayKind::Resume));
}

#[tokio::test]
async fn resume_picker_delete_last_listed_session_refreshes_to_empty() {
    let dir = tempfile::tempdir().unwrap();
    let (_, current) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(current.clone(), "sys".into())
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let (_, listed) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(listed.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("only other".into()).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);

    let handle = spawn_idle_handle_at(current.clone());
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    view.hosted = true;
    let pickers = view.session_pickers.clone();
    let systems = view.systems.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });
    input_tx.send(InputEvent::Line("/resume".into())).unwrap();
    input_tx
        .send(InputEvent::DeleteListedSession(listed.clone()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if pickers
                .lock()
                .expect("session_pickers")
                .last()
                .is_some_and(|entry| entry.as_ref().is_some_and(Vec::is_empty))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("picker should refresh to an empty list when no sessions remain");
    assert!(!listed.exists());
    assert!(!systems
        .lock()
        .expect("systems")
        .iter()
        .any(|line| line == "no previous session to resume"));
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn resume_picker_can_return_to_a_session_after_switching_away() {
    let dir = tempfile::tempdir().unwrap();
    let (id_a, path_a) = chat::create_session_file(dir.path()).unwrap();
    let (id_b, path_b) = chat::create_session_file(dir.path()).unwrap();
    let chat_a = ChatStateHandle::spawn(path_a.clone(), "old-sys".into())
        .await
        .unwrap();
    chat_a.push_user_message("from A".into()).await.unwrap();
    chat_a.shutdown_history().await.unwrap();
    let chat_b = ChatStateHandle::spawn(path_b.clone(), "old-sys".into())
        .await
        .unwrap();
    chat_b.push_user_message("from B".into()).await.unwrap();
    chat_b.shutdown_history().await.unwrap();

    let (permission, asks_rx) = InteractivePermission::pair();
    let factory = live_host_factory(
        dir.path().to_path_buf(),
        permission.clone(),
        Arc::new(AtomicUsize::new(0)),
    );
    let handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        test_sampler_config(),
        permission.clone(),
        Some(path_a.clone()),
        None,
        test_wiring(),
    )
    .await
    .unwrap();
    let _retained_history = handle.fork_handle().unwrap();
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let bound = view.bound_changes.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });
    for (path, id, count) in [(&path_b, &id_b, 2), (&path_a, &id_a, 3)] {
        input_tx
            .send(InputEvent::ResumeSession(path.clone()))
            .unwrap();
        timeout(Duration::from_secs(4), async {
            loop {
                let switched = {
                    let bound = bound.lock().unwrap();
                    bound.len() >= count && bound.last() == Some(id)
                };
                if switched {
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("session {id} should become active"));
        if id == &id_b {
            assert!(chat::SessionWriteLease::acquire(&path_a).is_ok());
        }
    }
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(5), ui).await.unwrap().unwrap();
    assert_eq!(code, 0);

    let jsonl_a = std::fs::read_to_string(&path_a).unwrap();
    let jsonl_b = std::fs::read_to_string(&path_b).unwrap();
    assert!(jsonl_a.contains("from A"));
    assert!(jsonl_b.contains("from B"));
    assert!(!jsonl_b.lines().next().unwrap().contains("old-sys"));
    assert_ne!(id_a, id_b);
}

#[cfg(unix)]
#[tokio::test]
async fn resume_busy_session_reports_a_toast_instead_of_a_transcript_error() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let (_, current) = chat::create_session_file(&cwd).unwrap();
    let (_, target) = chat::create_session_file(&cwd).unwrap();
    let other_writer = ChatStateHandle::spawn(target.clone(), "sys".into())
        .await
        .unwrap();
    other_writer
        .push_user_message("already open".into())
        .await
        .unwrap();

    let sampler = test_sampler_config();
    let mut wiring = test_wiring();
    let memory = super::session_ui::RouteMemory::install(&mut wiring, &sampler);
    let (permission, asks_rx) = InteractivePermission::pair();
    let factory = super::session_ui::host_session_factory(
        cwd,
        memory,
        permission.clone(),
        None,
        wiring.clone(),
        Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent)),
        Vec::new(),
    );
    let handle = spawn_idle_handle_at(current);
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    view.hosted = true;
    let systems = view.systems.clone();
    let toasts = view.toasts.clone();
    let kinds = view.toast_kinds.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle, events, permission, asks_rx, input_rx, None, None, sampler, wiring, factory,
            &mut view,
        )
        .await
    });
    input_tx.send(InputEvent::ResumeSession(target)).unwrap();
    timeout(Duration::from_secs(4), async {
        while toasts.lock().unwrap().is_empty()
            && !systems
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("cannot resume session"))
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("resume failure should be reported");
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), ui).await.unwrap().unwrap(),
        0
    );
    other_writer.shutdown_history().await.unwrap();

    assert_eq!(
        &*toasts.lock().unwrap(),
        &["Session is in use. Close it before resuming."]
    );
    assert_eq!(&*kinds.lock().unwrap(), &[ToastKind::Danger]);
    assert!(!systems
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("cannot resume session")));
}

#[tokio::test]
async fn resume_from_empty_current_deletes_abandoned_session() {
    let dir = tempfile::tempdir().unwrap();
    let (_, current) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(current.clone(), "sys".into())
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let (_, previous) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(previous.clone(), "old-sys".into())
        .await
        .unwrap();
    chat.push_user_message("from previous".into())
        .await
        .unwrap();
    drop(chat);

    let (permission, _asks_rx) = InteractivePermission::pair();
    let done = Arc::new(AtomicUsize::new(0));
    let factory = live_host_factory(dir.path().to_path_buf(), permission.clone(), done.clone());
    let handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        test_sampler_config(),
        permission,
        Some(current.clone()),
        None,
        test_wiring(),
    )
    .await
    .unwrap();
    let (ui, input_tx) = spawn_ui_with_factory(handle, factory, None, None).await;
    input_tx
        .send(InputEvent::ResumeSession(previous.clone()))
        .unwrap();
    timeout(Duration::from_secs(15), async {
        while done.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
        while current.exists() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("empty current session should be discarded after resume, before /exit");
    assert!(
        !current.exists(),
        "empty current session should be discarded after resume, before /exit"
    );
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish after /resume replacement")
        .expect("ui task");
    assert_eq!(code, 0);
    let jsonl = std::fs::read_to_string(&previous).unwrap();
    assert!(jsonl.contains("from previous"));
}

#[tokio::test]
async fn new_on_empty_session_does_not_create_another_file() {
    let dir = tempfile::tempdir().unwrap();
    let (_, current) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(current.clone(), "sys".into())
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let (permission, _asks_rx) = InteractivePermission::pair();
    let done = Arc::new(AtomicUsize::new(0));
    let factory = live_host_factory(dir.path().to_path_buf(), permission.clone(), done.clone());
    let handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        test_sampler_config(),
        permission,
        Some(current.clone()),
        None,
        test_wiring(),
    )
    .await
    .unwrap();
    let (ui, input_tx) = spawn_ui_with_factory(handle, factory, None, None).await;
    input_tx.send(InputEvent::Line("/new".into())).unwrap();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(done.load(Ordering::SeqCst), 0);
    assert_eq!(
        chat::list_session_paths(dir.path()).unwrap(),
        vec![current.clone()]
    );
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn session_exit_deletes_system_and_route_only() {
    let dir = tempfile::tempdir().unwrap();
    let (_, path) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.append_route(protocol::RouteItem {
        provider: "openai".into(),
        model: "gpt-5".into(),
        thinking: None,
    })
    .await
    .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);

    let handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(path.clone()),
        None,
        test_wiring(),
    )
    .await
    .unwrap();
    handle_exit(&handle, false).await;
    assert!(
        !path.exists(),
        "system plus one route is still an unused session"
    );
}

#[tokio::test]
async fn exit_without_user_turn_deletes_session() {
    let dir = tempfile::tempdir().unwrap();
    let (_, path) = chat::create_session_file(dir.path()).unwrap();
    drop(
        ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap(),
    );
    let (permission, _asks_rx) = InteractivePermission::pair();
    let done = Arc::new(AtomicUsize::new(0));
    let factory = live_host_factory(dir.path().to_path_buf(), permission.clone(), done.clone());
    let handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        test_sampler_config(),
        permission,
        Some(path.clone()),
        None,
        test_wiring(),
    )
    .await
    .unwrap();
    let (ui, input_tx) = spawn_ui_with_factory(handle, factory, None, None).await;
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
    assert!(!path.exists(), "unused empty session should be deleted");
}

#[tokio::test]
async fn slash_exit_during_stream_skips_partial_and_cancel_marker() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("exit.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let started = Arc::new(Notify::new());
    let (sampler, _) = scripted_handle(vec![ScriptedResponse::PrefixGated {
        prefix: vec![SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "partial before exit".into(),
        }],
        started: started.clone(),
        release: Arc::new(Notify::new()),
        suffix: vec![],
    }]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_owned(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    let (ui, input_tx, ..) = spawn_recording_ui(
        handle,
        hanging_factory(Arc::new(AtomicUsize::new(0))),
        Some("keep this".into()),
    )
    .await;
    timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), ui).await.unwrap().unwrap(),
        0
    );
    let log = std::fs::read_to_string(path).unwrap();
    assert!(log.contains("keep this"));
    assert!(!log.contains("turn_aborted"));
    assert!(!log.contains("partial before exit"));
}

#[tokio::test]
async fn exit_after_user_turn_keeps_session() {
    let dir = tempfile::tempdir().unwrap();
    let (_, path) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("keep this".into()).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let (permission, _asks_rx) = InteractivePermission::pair();
    let done = Arc::new(AtomicUsize::new(0));
    let factory = live_host_factory(dir.path().to_path_buf(), permission.clone(), done.clone());
    let handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        test_sampler_config(),
        permission,
        Some(path.clone()),
        None,
        test_wiring(),
    )
    .await
    .unwrap();
    let (ui, input_tx) = spawn_ui_with_factory(handle, factory, None, None).await;
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("keep this"));
}

struct CompactLatch {
    compact_started: Arc<Notify>,
    compact_count: Arc<AtomicUsize>,
    prompt_count: Arc<AtomicUsize>,
    cancel_count: Arc<AtomicUsize>,
    last_drop_queue: Arc<Mutex<Option<bool>>>,
}

fn spawn_latched_compact_handle(
    cancel_open: oneshot::Receiver<()>,
) -> (SessionHandle, CompactLatch) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let compact_started = Arc::new(Notify::new());
    let compact_count = Arc::new(AtomicUsize::new(0));
    let prompt_count = Arc::new(AtomicUsize::new(0));
    let cancel_count = Arc::new(AtomicUsize::new(0));
    let last_drop_queue = Arc::new(Mutex::new(None));
    let latch = CompactLatch {
        compact_started: compact_started.clone(),
        compact_count: compact_count.clone(),
        prompt_count: prompt_count.clone(),
        cancel_count: cancel_count.clone(),
        last_drop_queue: last_drop_queue.clone(),
    };
    tokio::spawn(async move {
        let mut gate = Some(cancel_open);
        let mut compact_respond = None;
        while let Some(cmd) = cmd_rx.recv().await {
            let drop_queue = !matches!(
                cmd,
                SessionCommand::Cancel {
                    drop_queue: false,
                    ..
                }
            );
            match cmd {
                SessionCommand::Compact {
                    focus: _,
                    respond_to,
                } => {
                    compact_count.fetch_add(1, Ordering::SeqCst);
                    compact_started.notify_one();
                    compact_respond = Some(respond_to);
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::error(
                        "compact is already running. Wait for it to finish and try again.",
                    ));
                }
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    *last_drop_queue.lock().unwrap() = Some(drop_queue);
                    cancel_count.fetch_add(1, Ordering::SeqCst);
                    if let Some(rx) = gate.take() {
                        let _ = rx.await;
                    }
                    drop(compact_respond.take());
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    prompt_count.fetch_add(1, Ordering::SeqCst);
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::Delete { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::ReloadResources { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. }
                | SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_latched_compact_handle does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(event_tx);
    });
    (
        SessionHandle::from_parts(
            cmd_tx,
            event_rx,
            "compact-latch".into(),
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/compact-latch.jsonl"),
            Arc::new(AtomicPermission::deny_by_default()),
        ),
        latch,
    )
}

async fn start_compact_ui(
    cancel_open: oneshot::Receiver<()>,
) -> (tokio::task::JoinHandle<i32>, InputEventSender, CompactLatch) {
    let (handle, latch) = spawn_latched_compact_handle(cancel_open);
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        None,
        test_sampler_config(),
        test_wiring(),
    ));
    input_tx.send(InputEvent::Line("/compact".into())).unwrap();
    timeout(Duration::from_secs(2), latch.compact_started.notified())
        .await
        .expect("compact should start");
    (ui, input_tx, latch)
}

async fn assert_ui_still_running(ui: &mut tokio::task::JoinHandle<i32>, what: &str) {
    tokio::select! {
        result = &mut *ui => panic!("{what}: ui exited before cancel ack: {result:?}"),
        _ = sleep(Duration::from_millis(80)) => {}
    }
}

#[tokio::test]
async fn eof_during_compact_waits_for_cancel_ack() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (mut ui, input_tx, latch) = start_compact_ui(open_rx).await;

    input_tx.send(InputEvent::Eof).unwrap();
    assert_ui_still_running(&mut ui, "eof during compact").await;
    assert!(
        latch.cancel_count.load(Ordering::SeqCst) >= 1,
        "eof during compact must send Cancel"
    );

    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after compact cancel ack")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn input_error_during_compact_waits_for_cancel_ack() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (mut ui, input_tx, latch) = start_compact_ui(open_rx).await;

    input_tx
        .send(InputEvent::Error("reedline failed".into()))
        .unwrap();
    assert_ui_still_running(&mut ui, "input error during compact").await;
    assert!(
        latch.cancel_count.load(Ordering::SeqCst) >= 1,
        "input error during compact must send Cancel"
    );

    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after compact cancel ack")
        .expect("ui task");
    assert_eq!(code, 1);
}

#[tokio::test]
async fn ctrl_c_during_compact_sends_cancel_without_exiting() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (mut ui, input_tx, latch) = start_compact_ui(open_rx).await;

    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    assert_ui_still_running(&mut ui, "first ctrl-c during compact").await;
    assert!(
        latch.cancel_count.load(Ordering::SeqCst) >= 1,
        "ctrl-c during compact must send Cancel"
    );

    let _ = open_tx.send(());
    assert_ui_still_running(&mut ui, "after compact cancel ack").await;

    input_tx.send(InputEvent::Eof).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after eof")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn ctrl_c_keep_queue_compact_sends_true() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (mut ui, input_tx, latch) = start_compact_ui(open_rx).await;
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    assert_ui_still_running(&mut ui, "first ctrl-c during compact").await;
    assert_eq!(
        *latch.last_drop_queue.lock().unwrap(),
        Some(true),
        "manual compact Ctrl+C must drop_queue"
    );
    let _ = open_tx.send(());
    assert_ui_still_running(&mut ui, "after compact cancel ack").await;
    input_tx.send(InputEvent::Eof).unwrap();
    let code = timeout(Duration::from_secs(2), ui).await.unwrap().unwrap();
    assert_eq!(code, 0);
}

#[tokio::test]
async fn compact_does_not_block_prompt_input() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (ui, input_tx, latch) = start_compact_ui(open_rx).await;

    input_tx
        .send(InputEvent::Line("hello while compact".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while latch.prompt_count.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("prompt submitted during compact must reach the actor");
    assert_eq!(latch.compact_count.load(Ordering::SeqCst), 1);

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn second_compact_while_running_is_rejected() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (ui, input_tx, latch) = start_compact_ui(open_rx).await;

    input_tx.send(InputEvent::Line("/compact".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    assert_eq!(latch.compact_count.load(Ordering::SeqCst), 1);

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
}

struct RewindLatch {
    rewind_started: Arc<Notify>,
    rewind_count: Arc<AtomicUsize>,
    prompt_count: Arc<AtomicUsize>,
    cancel_count: Arc<AtomicUsize>,
}

fn successful_rewind_report() -> RewindReport {
    RewindReport {
        message: "rewound".into(),
        prompt_text: Some("line one\nline two".into()),
        ..Default::default()
    }
}

fn spawn_latched_rewind_handle(cancel_open: oneshot::Receiver<()>) -> (SessionHandle, RewindLatch) {
    spawn_latched_rewind_handle_at(
        cancel_open,
        PathBuf::from("/tmp/rewind-latch.jsonl"),
        successful_rewind_report(),
    )
}

fn spawn_latched_rewind_handle_at(
    complete: oneshot::Receiver<()>,
    session_path: PathBuf,
    report: RewindReport,
) -> (SessionHandle, RewindLatch) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let rewind_started = Arc::new(Notify::new());
    let rewind_count = Arc::new(AtomicUsize::new(0));
    let prompt_count = Arc::new(AtomicUsize::new(0));
    let cancel_count = Arc::new(AtomicUsize::new(0));
    let latch = RewindLatch {
        rewind_started: rewind_started.clone(),
        rewind_count: rewind_count.clone(),
        prompt_count: prompt_count.clone(),
        cancel_count: cancel_count.clone(),
    };
    tokio::spawn(async move {
        let mut gate = Some(complete);
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Rewind { respond_to, .. } => {
                    rewind_count.fetch_add(1, Ordering::SeqCst);
                    rewind_started.notify_one();
                    if let Some(rx) = gate.take() {
                        let _ = rx.await;
                    }
                    let _ = respond_to.send(report.clone());
                }
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    cancel_count.fetch_add(1, Ordering::SeqCst);
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    prompt_count.fetch_add(1, Ordering::SeqCst);
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::Compact {
                    focus: _,
                    respond_to,
                } => {
                    let _ = respond_to.send(Err(
                        "rewind is already running. Wait for it to finish and try again.".into(),
                    ));
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(test_history_snapshot(vec![
                        ConversationItem::indexed_user("latest prompt", 1),
                    ])
                    .await));
                }
                SessionCommand::Delete { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::ReloadResources { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. }
                | SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_latched_rewind_handle_at does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(event_tx);
    });
    let cwd = session_path
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    (
        SessionHandle::from_parts(
            cmd_tx,
            event_rx,
            "rewind-latch".into(),
            cwd,
            session_path,
            Arc::new(AtomicPermission::deny_by_default()),
        ),
        latch,
    )
}

async fn start_rewind_ui(
    cancel_open: oneshot::Receiver<()>,
) -> (tokio::task::JoinHandle<i32>, InputEventSender, RewindLatch) {
    let (handle, latch) = spawn_latched_rewind_handle(cancel_open);
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        None,
        test_sampler_config(),
        test_wiring(),
    ));
    (ui, input_tx, latch)
}

async fn start_recording_rewind_ui(
    complete: oneshot::Receiver<()>,
    report: RewindReport,
) -> (
    tokio::task::JoinHandle<i32>,
    InputEventSender,
    RewindLatch,
    Arc<Mutex<Option<String>>>,
    Arc<Mutex<Vec<String>>>,
) {
    let (handle, latch) =
        spawn_latched_rewind_handle_at(complete, PathBuf::from("/tmp/rewind-latch.jsonl"), report);
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let input_text = view.input_text.clone();
    let systems = view.systems.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });
    (ui, input_tx, latch, input_text, systems)
}

async fn confirm_rewind(input_tx: &InputEventSender, latch: &RewindLatch) {
    input_tx
        .send(InputEvent::Line("/rewind 1 extra".into()))
        .unwrap();
    sleep(Duration::from_millis(50)).await;
    assert_eq!(latch.rewind_count.load(Ordering::SeqCst), 0);
    let rewind_started = latch.rewind_started.notified();
    input_tx.send(InputEvent::Line("y".into())).unwrap();
    timeout(Duration::from_secs(2), rewind_started)
        .await
        .expect("rewind should start");
}

#[tokio::test]
async fn rewind_does_not_block_prompt_input() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (mut ui, input_tx, latch) = start_rewind_ui(open_rx).await;
    confirm_rewind(&input_tx, &latch).await;

    input_tx
        .send(InputEvent::Line("hello while rewind".into()))
        .unwrap();
    assert_ui_still_running(&mut ui, "prompt during rewind").await;
    assert_eq!(latch.prompt_count.load(Ordering::SeqCst), 0);
    assert_eq!(latch.rewind_count.load(Ordering::SeqCst), 1);

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    assert_eq!(latch.cancel_count.load(Ordering::SeqCst), 0);
    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(latch.cancel_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rewind_in_flight_is_busy() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (ui, input_tx, latch) = start_rewind_ui(open_rx).await;
    confirm_rewind(&input_tx, &latch).await;

    input_tx.send(InputEvent::Line("/rewind".into())).unwrap();
    input_tx
        .send(InputEvent::Line("queued? no".into()))
        .unwrap();
    sleep(Duration::from_millis(50)).await;
    assert_eq!(latch.rewind_count.load(Ordering::SeqCst), 1);
    assert_eq!(latch.prompt_count.load(Ordering::SeqCst), 0);

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    assert_eq!(latch.cancel_count.load(Ordering::SeqCst), 0);
    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(latch.cancel_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rewind_confirmation_can_be_cancelled() {
    let (_open_tx, open_rx) = oneshot::channel::<()>();
    let (ui, input_tx, latch) = start_rewind_ui(open_rx).await;

    input_tx.send(InputEvent::Line("/rewind".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::Line("n".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    assert_eq!(latch.rewind_count.load(Ordering::SeqCst), 0);

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after cancelling rewind")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn successful_rewind_restores_prompt_in_view() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (ui, input_tx, latch, input_text, _systems) =
        start_recording_rewind_ui(open_rx, successful_rewind_report()).await;

    confirm_rewind(&input_tx, &latch).await;
    let _ = open_tx.send(());
    timeout(Duration::from_secs(2), async {
        loop {
            if input_text.lock().expect("input_text").as_deref() == Some("line one\nline two") {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("successful rewind should restore the prompt");

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn rewind_had_images_restores_text_only_notice() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let mut report = successful_rewind_report();
    report.prompt_text = Some("[Image: a.png] look".into());
    report.had_images = true;
    let (ui, input_tx, latch, input_text, systems) =
        start_recording_rewind_ui(open_rx, report).await;

    confirm_rewind(&input_tx, &latch).await;
    let _ = open_tx.send(());
    timeout(Duration::from_secs(2), async {
        loop {
            let text = input_text.lock().expect("input_text").clone();
            let lines = systems.lock().expect("systems").clone();
            if text.as_deref() == Some("[Image: a.png] look")
                && lines.iter().any(|line| line == "rewound · reattach images")
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("image rewind should restore plain text and the reattach notice");
    let lines = systems.lock().expect("systems").clone();
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.as_str() == "rewound · reattach images")
            .count(),
        1
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn rewind_had_images_text_only_omits_notice() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (ui, input_tx, latch, input_text, systems) =
        start_recording_rewind_ui(open_rx, successful_rewind_report()).await;

    confirm_rewind(&input_tx, &latch).await;
    let _ = open_tx.send(());
    timeout(Duration::from_secs(2), async {
        loop {
            if input_text.lock().expect("input_text").as_deref() == Some("line one\nline two") {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("text rewind should restore the prompt");
    assert!(
        !systems
            .lock()
            .expect("systems")
            .iter()
            .any(|line| line == "rewind restored text only; reattach images"),
        "text-only rewind must not ask to reattach images"
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn cancelling_rewind_confirmation_does_not_restore_prompt() {
    let (_open_tx, open_rx) = oneshot::channel::<()>();
    let (ui, input_tx, latch, input_text, _systems) =
        start_recording_rewind_ui(open_rx, successful_rewind_report()).await;

    input_tx.send(InputEvent::Line("/rewind".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::Line("n".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    assert_eq!(latch.rewind_count.load(Ordering::SeqCst), 0);
    assert_eq!(*input_text.lock().expect("input_text"), None);

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after cancelling rewind")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(*input_text.lock().expect("input_text"), None);
}

#[tokio::test]
async fn failed_rewind_does_not_restore_prompt() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let mut report = RewindReport::error(
        "rewind failed. Reopen the session and check its history before retrying.",
    );
    report.prompt_text = Some("should not restore".into());
    let (ui, input_tx, latch, input_text, systems) =
        start_recording_rewind_ui(open_rx, report).await;

    confirm_rewind(&input_tx, &latch).await;
    let _ = open_tx.send(());
    timeout(Duration::from_secs(2), async {
        loop {
            if systems.lock().expect("systems").iter().any(|text| {
                text == "rewind failed. Reopen the session and check its history before retrying."
            }) {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("failed rewind should surface an error");
    assert_eq!(*input_text.lock().expect("input_text"), None);

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(*input_text.lock().expect("input_text"), None);
}

#[tokio::test]
async fn delete_confirmation_sends_delete_and_exits_tui() {
    let shutdown = Arc::new(AtomicUsize::new(0));
    let handle = spawn_shutdown_counting_handle(shutdown.clone());
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx) = spawn_ui_with_factory(handle, factory, None, None).await;

    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    input_tx.send(InputEvent::DeleteConfirm).unwrap();

    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("delete should finish the UI")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(shutdown.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_delete_exits_tui_without_unexpected_actor_exit() {
    let handle = spawn_failed_delete_handle("disk error");
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, _toasts, _overlay) =
        spawn_recording_ui(handle, factory, None).await;

    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    input_tx.send(InputEvent::DeleteConfirm).unwrap();

    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("failed delete should finish the UI")
        .expect("ui task");
    assert_eq!(code, 1);
    let systems = systems.lock().expect("systems").clone();
    assert!(
        systems.iter().any(|text| text
            == "delete failed: disk error. Check session storage permissions before retrying."),
        "failed delete must surface the actor error: {systems:?}"
    );
    assert!(
        !systems
            .iter()
            .any(|text| text.contains("session actor exited unexpectedly")),
        "failed delete must not continue the loop after the actor exits: {systems:?}"
    );
}

#[tokio::test]
async fn busy_delete_requests_silent_cancellation() {
    let (mut rt, mut mailbox) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("busy".into());
    rt.pending_delete = true;
    let mut view = RecordingView::new();
    rt.dispatch_input(InputEvent::DeleteConfirm, &mut view)
        .await;
    assert!(matches!(
        mailbox.try_recv(),
        Ok(SessionCommand::CancelForShutdown { .. })
    ));
    assert!(matches!(rt.after_cancel, AfterCancel::Delete));
}

#[tokio::test]
async fn busy_delete_then_exit_still_deletes() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let delete_count = Arc::new(AtomicUsize::new(0));
    let shutdown_count = Arc::new(AtomicUsize::new(0));
    let handle =
        spawn_latched_counted_handle(open_rx, delete_count.clone(), shutdown_count.clone());
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, _toasts, _overlay) =
        spawn_recording_ui(handle, factory, Some("hi".into())).await;

    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    input_tx.send(InputEvent::DeleteConfirm).unwrap();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    assert!(
        systems
            .lock()
            .expect("systems")
            .iter()
            .any(|text| text
                == "session operation in progress. Wait for it to finish and try again."),
        "/exit after delete confirm must be rejected"
    );
    assert_eq!(delete_count.load(Ordering::SeqCst), 0);
    assert_eq!(shutdown_count.load(Ordering::SeqCst), 0);

    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("busy delete should finish the UI")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(delete_count.load(Ordering::SeqCst), 1);
    assert_eq!(shutdown_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn delete_in_progress_rejects_new() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let delete_count = Arc::new(AtomicUsize::new(0));
    let shutdown_count = Arc::new(AtomicUsize::new(0));
    let handle = spawn_gated_delete_handle(open_rx, delete_count.clone(), shutdown_count.clone());
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = hanging_factory(calls.clone());
    let (ui, input_tx, systems, _toasts, _overlay) =
        spawn_recording_ui(handle, factory, None).await;

    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    input_tx.send(InputEvent::DeleteConfirm).unwrap();
    timeout(Duration::from_secs(2), async {
        while delete_count.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("delete should start");
    input_tx.send(InputEvent::Line("/new".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        systems
            .lock()
            .expect("systems")
            .iter()
            .any(|text| text
                == "session operation in progress. Wait for it to finish and try again."),
        "/new during delete must be rejected"
    );

    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("delete should finish the UI")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(shutdown_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ctrl_c_dismisses_delete_overlay() {
    let (handle, _) = spawn_live_handle();
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (mut ui, input_tx, _systems, _toasts, overlay) =
        spawn_recording_ui(handle, factory, None).await;

    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if overlay.lock().expect("overlay").is_some() {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("delete overlay should open");

    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if overlay.lock().expect("overlay").is_none() {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("ctrl-c should dismiss the delete overlay");
    assert_ui_still_running(&mut ui, "ctrl-c dismissing delete overlay").await;

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn ctrl_c_aborts_pending_delete_after_confirm() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let delete_count = Arc::new(AtomicUsize::new(0));
    let shutdown_count = Arc::new(AtomicUsize::new(0));
    let handle =
        spawn_latched_counted_handle(open_rx, delete_count.clone(), shutdown_count.clone());
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (mut ui, input_tx, _systems, _toasts, _overlay) =
        spawn_recording_ui(handle, factory, Some("hi".into())).await;

    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    input_tx.send(InputEvent::DeleteConfirm).unwrap();
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    assert_ui_still_running(&mut ui, "ctrl-c after delete confirm").await;
    assert_eq!(delete_count.load(Ordering::SeqCst), 0);

    let _ = open_tx.send(());
    assert_ui_still_running(&mut ui, "after cancel ack with aborted delete").await;
    assert_eq!(delete_count.load(Ordering::SeqCst), 0);

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(delete_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn permission_ask_dismisses_delete_overlay_and_ctrl_c_cancels_ask() {
    let delete_count = Arc::new(AtomicUsize::new(0));
    let shutdown_count = Arc::new(AtomicUsize::new(0));
    let handle = spawn_gated_delete_handle(
        oneshot::channel::<()>().1,
        delete_count.clone(),
        shutdown_count.clone(),
    );
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (mut ui, input_tx, permission, overlay, permission_ask) =
        spawn_recording_ui_with_permission(handle, factory, None).await;

    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if overlay.lock().expect("overlay").is_some() {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("delete overlay should open");

    let request = tokio::spawn({
        let permission = permission.clone();
        async move { permission.request("write_file", "diff", None).await }
    });
    timeout(Duration::from_secs(2), async {
        loop {
            if permission_ask.lock().expect("permission_ask").is_some() {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("permission ask should be shown");
    assert!(
        overlay.lock().expect("overlay").is_none(),
        "permission ask must dismiss the delete overlay"
    );

    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    let decision = timeout(Duration::from_secs(2), request)
        .await
        .expect("ctrl-c should resolve the permission request")
        .expect("permission task");
    assert_eq!(decision, PermissionDecision::Cancelled);
    assert_eq!(delete_count.load(Ordering::SeqCst), 0);
    assert_ui_still_running(&mut ui, "ctrl-c cancelling permission over delete").await;

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(delete_count.load(Ordering::SeqCst), 0);
}

fn two_session_files() -> (tempfile::TempDir, String, PathBuf, String, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let (id_a, path_a) = chat::create_session_file(dir.path()).unwrap();
    let (id_b, path_b) = chat::create_session_file(dir.path()).unwrap();
    std::fs::write(&path_a, "{\"type\":\"system\",\"content\":\"a\"}\n").unwrap();
    std::fs::write(&path_b, "{\"type\":\"system\",\"content\":\"b\"}\n").unwrap();
    (dir, id_a, path_a, id_b, path_b)
}

async fn spawn_recording_ui_with_permission(
    handle: SessionHandle,
    factory: SessionFactory,
    first_prompt: Option<String>,
) -> (
    tokio::task::JoinHandle<i32>,
    InputEventSender,
    Arc<InteractivePermission>,
    Arc<Mutex<Option<()>>>,
    Arc<Mutex<Option<(String, String)>>>,
) {
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let delete_overlay = view.delete_overlay.clone();
    let permission_ask = view.permission_ask.clone();
    let ui_permission = permission.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            ui_permission,
            asks_rx,
            input_rx,
            None,
            first_prompt,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });
    (ui, input_tx, permission, delete_overlay, permission_ask)
}

async fn spawn_recording_ui(
    handle: SessionHandle,
    factory: SessionFactory,
    first_prompt: Option<String>,
) -> (
    tokio::task::JoinHandle<i32>,
    InputEventSender,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Option<()>>>,
) {
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let systems = view.systems.clone();
    let toasts = view.toasts.clone();
    let delete_overlay = view.delete_overlay.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            first_prompt,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });
    (ui, input_tx, systems, toasts, delete_overlay)
}

async fn spawn_ui_with_factory(
    handle: SessionHandle,
    factory: SessionFactory,
    first_prompt: Option<String>,
    term_rx: Option<TerminalEventReceiver>,
) -> (tokio::task::JoinHandle<i32>, InputEventSender) {
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let ui = tokio::spawn(async move {
        let mut view = NullView::default();
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            term_rx,
            first_prompt,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });
    (ui, input_tx)
}

fn spawn_live_handle() -> (SessionHandle, Arc<AtomicUsize>) {
    let prompts = Arc::new(AtomicUsize::new(0));
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let prompt_count = prompts.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    prompt_count.fetch_add(1, Ordering::SeqCst);
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::Compact {
                    focus: _,
                    respond_to,
                } => {
                    let _ = respond_to.send(Ok(false));
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::default());
                }
                SessionCommand::Delete { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReloadResources { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. }
                | SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_live_handle does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(event_tx);
    });
    (
        SessionHandle::from_parts(
            cmd_tx,
            event_rx,
            "live".into(),
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/live.jsonl"),
            Arc::new(AtomicPermission::deny_by_default()),
        ),
        prompts,
    )
}

fn spawn_latched_counted_handle(
    open: oneshot::Receiver<()>,
    delete_count: Arc<AtomicUsize>,
    shutdown_count: Arc<AtomicUsize>,
) -> SessionHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    tokio::spawn(async move {
        let mut gate = Some(open);
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    if let Some(rx) = gate.take() {
                        let _ = rx.await;
                    }
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => {
                    shutdown_count.fetch_add(1, Ordering::SeqCst);
                    break;
                }
                SessionCommand::Compact {
                    focus: _,
                    respond_to,
                } => {
                    let _ = respond_to.send(Ok(false));
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::default());
                }
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::Delete { respond_to } => {
                    delete_count.fetch_add(1, Ordering::SeqCst);
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReloadResources { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. }
                | SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_latched_counted_handle does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(event_tx);
    });
    SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "latched-counted".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/latched-counted.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
}

fn spawn_gated_delete_handle(
    open: oneshot::Receiver<()>,
    delete_count: Arc<AtomicUsize>,
    shutdown_count: Arc<AtomicUsize>,
) -> SessionHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    tokio::spawn(async move {
        let mut gate = Some(open);
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => {
                    shutdown_count.fetch_add(1, Ordering::SeqCst);
                    break;
                }
                SessionCommand::Compact {
                    focus: _,
                    respond_to,
                } => {
                    let _ = respond_to.send(Ok(false));
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::default());
                }
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::Delete { respond_to } => {
                    delete_count.fetch_add(1, Ordering::SeqCst);
                    if let Some(rx) = gate.take() {
                        let _ = rx.await;
                    }
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReloadResources { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. }
                | SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_gated_delete_handle does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(event_tx);
    });
    SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "gated-delete".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/gated-delete.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
}

fn spawn_failed_delete_handle(message: &'static str) -> SessionHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::Compact {
                    focus: _,
                    respond_to,
                } => {
                    let _ = respond_to.send(Ok(false));
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::default());
                }
                SessionCommand::Delete { respond_to } => {
                    let _ = respond_to.send(Err(message.into()));
                    break;
                }
                SessionCommand::ReloadResources { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. }
                | SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_failed_delete_handle does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(event_tx);
    });
    SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "failed-delete".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/failed-delete.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
}

fn spawn_shutdown_counting_handle(shutdown: Arc<AtomicUsize>) -> SessionHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    shutdown.fetch_add(1, Ordering::SeqCst);
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => {
                    shutdown.fetch_add(1, Ordering::SeqCst);
                    break;
                }
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::Compact {
                    focus: _,
                    respond_to,
                } => {
                    let _ = respond_to.send(Ok(false));
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::default());
                }
                SessionCommand::Delete { respond_to } => {
                    shutdown.fetch_add(1, Ordering::SeqCst);
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReloadResources { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. }
                | SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_shutdown_counting_handle does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(event_tx);
    });
    SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "candidate".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/candidate.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
}

#[tokio::test]
async fn busy_resume_waits_for_cancel_ack_before_factory() {
    let (_dir, _id_a, path_a, _id_b, path_b) = two_session_files();
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let handle = spawn_latched_handle_at(open_rx, path_a, false);
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = hanging_factory(calls.clone());
    let (ui, input_tx) = spawn_ui_with_factory(handle, factory, Some("hi".into()), None).await;

    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::ResumeSession(path_b)).unwrap();
    sleep(Duration::from_millis(80)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "factory must wait for cancel ack"
    );

    let _ = open_tx.send(());
    timeout(Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("factory should start after cancel ack");

    drop(input_tx);
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after input exit")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn queued_prompt_resume_enters_cancelling_not_creating() {
    let (_dir, _id_a, path_a, _id_b, path_b) = two_session_files();
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let handle = spawn_latched_handle_at(open_rx, path_a, true);
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = hanging_factory(calls.clone());
    let (ui, input_tx) = spawn_ui_with_factory(handle, factory, Some("one".into()), None).await;

    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::Line("two".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::ResumeSession(path_b)).unwrap();
    sleep(Duration::from_millis(80)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "queued prompt must enter Cancelling, not Creating"
    );

    let _ = open_tx.send(());
    drop(input_tx);
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after input exit")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn resume_waits_for_rewind_without_cancel() {
    let (_dir, _id_a, path_a, _id_b, path_b) = two_session_files();
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (handle, latch) =
        spawn_latched_rewind_handle_at(open_rx, path_a, successful_rewind_report());
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = hanging_factory(calls.clone());
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let ui = tokio::spawn(async move {
        let mut view = NullView::default();
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });
    confirm_rewind(&input_tx, &latch).await;
    input_tx.send(InputEvent::ResumeSession(path_b)).unwrap();
    sleep(Duration::from_millis(80)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(latch.cancel_count.load(Ordering::SeqCst), 0);

    let _ = open_tx.send(());
    timeout(Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("factory should start after rewind finishes");
    assert_eq!(latch.cancel_count.load(Ordering::SeqCst), 0);

    drop(input_tx);
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after input exit")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn ctrl_c_during_rewind_toasts_and_does_not_cancel() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (handle, latch) = spawn_latched_rewind_handle(open_rx);
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    view.hosted = true;
    let toasts = view.toasts.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });
    confirm_rewind(&input_tx, &latch).await;
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    sleep(Duration::from_millis(50)).await;
    assert!(
        toasts
            .lock()
            .expect("toasts")
            .iter()
            .any(|t| t == "rewind cannot be stopped. Wait for it to finish before continuing."),
        "ctrl-c during rewind must toast"
    );
    assert_eq!(latch.cancel_count.load(Ordering::SeqCst), 0);

    let mut ui = ui;
    assert_ui_still_running(&mut ui, "ctrl-c during rewind").await;
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after rewind")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(latch.cancel_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn eof_during_rewind_waits_without_cancel() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (mut ui, input_tx, latch) = start_rewind_ui(open_rx).await;
    confirm_rewind(&input_tx, &latch).await;

    input_tx.send(InputEvent::Eof).unwrap();
    assert_ui_still_running(&mut ui, "eof during rewind").await;
    assert_eq!(latch.cancel_count.load(Ordering::SeqCst), 0);

    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after rewind")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(latch.cancel_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn replacement_future_keeps_terminal_and_tick_progressing() {
    let (handle, _) = spawn_live_handle();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let (term_tx, term_rx) = terminal_event_channel();
    let mut view = RecordingView::new();
    let ticks = view.ticks.clone();
    let terminals = view.terminal_events.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = hanging_factory(calls.clone());
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            Some(term_rx),
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });
    input_tx.send(InputEvent::Line("/clear".into())).unwrap();
    timeout(Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("creating should start");

    let before_ticks = ticks.load(Ordering::SeqCst);
    term_tx
        .send(
            TerminalEventCapture::default().capture(crossterm::event::Event::Resize(80, 24), None),
        )
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while terminals.load(Ordering::SeqCst) < 1 || ticks.load(Ordering::SeqCst) <= before_ticks {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("terminal and tick must progress during replacement");

    drop(input_tx);
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after input exit")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn replacement_failure_keeps_old_session_alive() {
    let (handle, prompts) = spawn_live_handle();
    let factory: SessionFactory = Arc::new(|_| Box::pin(async { Err("injected failure".into()) }));
    let (ui, input_tx) = spawn_ui_with_factory(handle, factory, None, None).await;
    input_tx.send(InputEvent::Line("/clear".into())).unwrap();
    sleep(Duration::from_millis(80)).await;
    input_tx
        .send(InputEvent::Line("hello after fail".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while prompts.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("old session must still accept Prompt after replacement failure");
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn uninstalled_candidate_is_shutdown_on_input_exit() {
    let (handle, _) = spawn_live_handle();
    let shutdown = Arc::new(AtomicUsize::new(0));
    let created = Arc::new(Notify::new());
    let factory_shutdown = shutdown.clone();
    let factory_created = created.clone();
    let factory: SessionFactory = Arc::new(move |_| {
        let shutdown = factory_shutdown.clone();
        let created = factory_created.clone();
        Box::pin(async move {
            let candidate = spawn_shutdown_counting_handle(shutdown);
            let prepared = PreparedSession::from_handle(candidate).await?;
            created.notify_one();
            std::future::pending::<()>().await;
            Ok(prepared)
        })
    });
    let (ui, input_tx) = spawn_ui_with_factory(handle, factory, None, None).await;
    input_tx.send(InputEvent::Line("/clear".into())).unwrap();
    timeout(Duration::from_secs(2), created.notified())
        .await
        .expect("candidate should be created");
    drop(input_tx);
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after input exit")
        .expect("ui task");
    assert_eq!(code, 0);
    timeout(Duration::from_secs(2), async {
        while shutdown.load(Ordering::SeqCst) == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("dropping Creating must shut down the uninstalled candidate");
}

fn spawn_injectable_live_handle() -> (SessionHandle, SessionEventSender) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let inject = event_tx.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::Compact {
                    focus: _,
                    respond_to,
                } => {
                    let _ = respond_to.send(Ok(false));
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::default());
                }
                SessionCommand::Delete { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReloadResources { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. }
                | SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_injectable_live_handle does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(event_tx);
    });
    (
        SessionHandle::from_parts(
            cmd_tx,
            event_rx,
            "inject".into(),
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/inject.jsonl"),
            Arc::new(AtomicPermission::deny_by_default()),
        ),
        inject,
    )
}

#[tokio::test]
async fn turn_ended_during_creating_keeps_ui_operation() {
    let (handle, inject) = spawn_injectable_live_handle();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let ui_ops = view.ui_ops.clone();
    let turn_ended = view.turn_ended.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = hanging_factory(calls.clone());
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await
    });
    input_tx.send(InputEvent::Line("/clear".into())).unwrap();
    timeout(Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("Creating should start");

    {
        let ops = ui_ops.lock().expect("ui_ops");
        assert_eq!(
            ops.last().cloned(),
            Some(Some(UiOperation::Clearing)),
            "entering Creating must set the UI operation: {ops:?}"
        );
    }

    inject
        .send(SessionEvent::TurnEnded {
            report: None,
            prompt_id: "late".into(),
            outcome: TurnOutcome::Completed {
                final_text: String::new(),
            },
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while turn_ended.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("TurnEnded must be applied during Creating");

    {
        let ops = ui_ops.lock().expect("ui_ops");
        assert_eq!(
            ops.last().cloned(),
            Some(Some(UiOperation::Clearing)),
            "TurnEnded must not clear UI Creating operation: {ops:?}"
        );
        assert!(
            !ops.iter().any(|op| op.is_none()),
            "TurnEnded must not call set_ui_operation(None) during Creating: {ops:?}"
        );
    }

    drop(input_tx);
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after input exit")
        .expect("ui task");
    assert_eq!(code, 0);
}

fn spawn_hanging_reconnect_handle() -> (
    SessionHandle,
    SessionEventSender,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let inject = event_tx.clone();
    let reconnects = Arc::new(AtomicUsize::new(0));
    let reconnect_count = reconnects.clone();
    let cancels = Arc::new(AtomicUsize::new(0));
    let cancel_count = cancels.clone();
    tokio::spawn(async move {
        let mut held = None;
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Prompt { respond_to, .. }
                | SessionCommand::SkillPrompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    cancel_count.fetch_add(1, Ordering::SeqCst);
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::Compact { respond_to, .. } => {
                    let _ = respond_to.send(Ok(false));
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::default());
                }
                SessionCommand::Delete { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReloadResources { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. } => {
                    reconnect_count.fetch_add(1, Ordering::SeqCst);
                    held = Some(respond_to);
                }
                SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_hanging_reconnect_handle does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(held);
        drop(event_tx);
    });
    (
        SessionHandle::from_parts(
            cmd_tx,
            event_rx,
            "hang-reconnect".into(),
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/hang-reconnect.jsonl"),
            Arc::new(AtomicPermission::deny_by_default()),
        ),
        inject,
        reconnects,
        cancels,
    )
}

fn poison_servers(name: &str) -> Vec<McpServerInfo> {
    vec![McpServerInfo {
        name: name.into(),
        status: McpServerStatus::Ready,
        tool_count: 9,
        last_error: None,
    }]
}

#[tokio::test]
async fn hanging_mcp_reconnect_still_handles_keyboard_ctrl_c_and_quit() {
    let (handle, _inject, reconnects, _cancels) = spawn_hanging_reconnect_handle();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let (term_tx, term_rx) = terminal_event_channel();
    let mut view = RecordingView::new();
    let systems = view.systems.clone();
    let ticks = view.ticks.clone();
    let terminals = view.terminal_events.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            Some(term_rx),
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });

    input_tx
        .send(InputEvent::Line("/mcp reconnect docs".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while reconnects.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("reconnect must be submitted before connect finishes");
    timeout(Duration::from_secs(2), async {
        loop {
            if systems
                .lock()
                .expect("systems")
                .iter()
                .any(|line| line.contains("reconnecting docs"))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("reconnect start must be visible while still hanging");

    let before_ticks = ticks.load(Ordering::SeqCst);
    term_tx
        .send(TerminalEventCapture::default().capture(
            crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('x'),
                crossterm::event::KeyModifiers::NONE,
            )),
            None,
        ))
        .unwrap();
    input_tx
        .send(InputEvent::Line("hello during reconnect".into()))
        .unwrap();
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while terminals.load(Ordering::SeqCst) < 1 || ticks.load(Ordering::SeqCst) <= before_ticks {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("keyboard, ticks, and ctrl-c must be handled before reconnect completes");
    assert_eq!(reconnects.load(Ordering::SeqCst), 1);

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("quit must not wait for hanging reconnect")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn hanging_mcp_reconnect_second_submit_is_busy() {
    let (handle, _inject, reconnects, _cancels) = spawn_hanging_reconnect_handle();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let systems = view.systems.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });

    input_tx
        .send(InputEvent::Line("/mcp reconnect docs".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while reconnects.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("first reconnect must be submitted");
    timeout(Duration::from_secs(2), async {
        loop {
            if systems
                .lock()
                .expect("systems")
                .iter()
                .any(|line| line.contains("reconnecting docs"))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("reconnect start must be visible");

    input_tx
        .send(InputEvent::McpsReconnect {
            server: "docs".into(),
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if systems
                .lock()
                .expect("systems")
                .iter()
                .any(|line| line.contains("busy"))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("in-flight mcp_rx must report busy");
    assert_eq!(
        reconnects.load(Ordering::SeqCst),
        1,
        "second reconnect must not overwrite the in-flight oneshot"
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("quit must not wait for hanging reconnect")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn stale_epoch_mcp_status_after_clear_does_not_update_new_session() {
    let (handle, inject, _, _) = spawn_hanging_reconnect_handle();
    let cleared = Arc::new(AtomicUsize::new(0));
    let factory_cleared = cleared.clone();
    let factory: SessionFactory = Arc::new(move |_| {
        let factory_cleared = factory_cleared.clone();
        Box::pin(async move {
            let (next, _, _, _) = spawn_hanging_reconnect_handle();
            factory_cleared.fetch_add(1, Ordering::SeqCst);
            PreparedSession::from_handle(next).await
        })
    });
    let (ui, input_tx, systems, _, _) = spawn_recording_ui(handle, factory, None).await;

    let _ = inject.send(SessionEvent::McpServersUpdated {
        epoch: 1,
        operation_id: "op-old".into(),
        generation: 1,
        servers: poison_servers("docs"),
    });
    input_tx.send(InputEvent::Line("/mcp".into())).unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if systems
                .lock()
                .expect("systems")
                .iter()
                .any(|line| line.contains("docs") && line.contains("ready"))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("matching epoch should update status cache");

    let _ = inject.send(SessionEvent::McpServersUpdated {
        epoch: 99,
        operation_id: "op-stale".into(),
        generation: 9,
        servers: poison_servers("poison"),
    });
    input_tx.send(InputEvent::Line("/mcp".into())).unwrap();
    sleep(Duration::from_millis(80)).await;
    {
        let lines = systems.lock().expect("systems");
        assert!(
            !lines.iter().any(|line| line.contains("poison")),
            "stale epoch must not change MCP cache: {lines:?}"
        );
    }

    input_tx.send(InputEvent::Line("/clear".into())).unwrap();
    timeout(Duration::from_secs(2), async {
        while cleared.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("clear should install a new session");
    sleep(Duration::from_millis(50)).await;
    let _ = inject.send(SessionEvent::McpServersUpdated {
        epoch: 1,
        operation_id: "op-after-clear".into(),
        generation: 2,
        servers: poison_servers("stale-after-clear"),
    });
    input_tx.send(InputEvent::Line("/mcp".into())).unwrap();
    sleep(Duration::from_millis(80)).await;
    {
        let lines = systems.lock().expect("systems");
        assert!(
            !lines.iter().any(|line| line.contains("stale-after-clear")),
            "old-epoch events after clear must not change the new session: {lines:?}"
        );
    }

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

fn spawn_hanging_skill_handle() -> (SessionHandle, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join(".tandrio").join("skills").join("review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review the diff.\n---\nbody\n",
    )
    .unwrap();
    let catalog = discover(
        &DiscoveryRoots {
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        },
        &SkillsConfig::default(),
    )
    .expect("discover review skill");
    let extensions = ExtensionOps::disabled();
    extensions.replace_skills(Arc::new(catalog));
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let skills = Arc::new(AtomicUsize::new(0));
    let prompts = Arc::new(AtomicUsize::new(0));
    let skill_count = skills.clone();
    let prompt_count = prompts.clone();
    tokio::spawn(async move {
        let mut held = None;
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::SkillPrompt { respond_to, .. } => {
                    skill_count.fetch_add(1, Ordering::SeqCst);
                    held = Some(respond_to);
                }
                SessionCommand::Prompt { respond_to, .. } => {
                    prompt_count.fetch_add(1, Ordering::SeqCst);
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::ForkBarrier { .. } => {
                    panic!("fork transaction is unsupported by this UI test actor");
                }
                SessionCommand::SnapshotForSubagent { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::MarkSubagentTaint { respond_to, .. } => {
                    let _ = respond_to.send(Err("no open parent checkpoint".into()));
                }
                SessionCommand::SubmitSubagentPrompt {
                    accept, respond_to, ..
                }
                | SessionCommand::SubmitSubagentUserPrompt {
                    accept, respond_to, ..
                } => {
                    let _ = accept.send(Err("session shut down".into()));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                SessionCommand::CancelTurn { respond_to, .. } => {
                    let _ = respond_to.send(tools::HostCancelOutcome::StaleOrIdle);
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReleaseTurn { .. } => {}
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::ReadTaskLogPage { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::KillSessionTask { respond_to, .. } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::DrainAgentInbox { accept, .. } => {
                    let _ = accept.send(Err("session shut down".into()));
                }
                SessionCommand::SnapshotForFork { respond_to } => {
                    let _ = respond_to.send(Err("session shut down".into()));
                }
                SessionCommand::Shutdown => break,
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    let _ = respond_to.send(Vec::new());
                }
                SessionCommand::Compact { respond_to, .. } => {
                    let _ = respond_to.send(Ok(false));
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::default());
                }
                SessionCommand::Delete { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ReloadResources { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::Reconnect { respond_to, .. }
                | SessionCommand::Reload { respond_to, .. }
                | SessionCommand::SkillsReload { respond_to, .. }
                | SessionCommand::SetSkillEnabled { respond_to, .. }
                | SessionCommand::SetModel { respond_to, .. }
                | SessionCommand::SetEffort { respond_to, .. }
                | SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Err("busy".into()));
                }
                SessionCommand::QueueRemove { .. }
                | SessionCommand::QueueBeginEdit { .. }
                | SessionCommand::QueueAbortEdit { .. }
                | SessionCommand::QueueEdit { .. }
                | SessionCommand::QueueEditDeferred { .. }
                | SessionCommand::QueueReorder { .. }
                | SessionCommand::QueueSendNow { .. }
                | SessionCommand::QueueInterrupt { .. }
                | SessionCommand::QueueSteer { .. }
                | SessionCommand::ResolveSteerLease { .. } => {}
                SessionCommand::LeasePendingSteers { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::QueueTake { respond_to, .. } => {
                    let _ = respond_to.send(None);
                }
                SessionCommand::SetAutoCompactThreshold { .. } => {}
                SessionCommand::ReplaceRoutes { respond_to, .. }
                | SessionCommand::SetSmallModel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReadAutoCompactThreshold { .. } => {}
                SessionCommand::SubmitConfig { .. } => {
                    panic!("spawn_hanging_skill_handle does not support SubmitConfig");
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ExtensionCompleted { .. }
                | SessionCommand::SkillsReloadCompleted { .. }
                | SessionCommand::ReloadResourcesCompleted { .. }
                | SessionCommand::SkillsDirtyRefreshCompleted { .. }
                | SessionCommand::PersistAcceptedBackgroundWakeTaint { .. } => {}
                SessionCommand::InsertLocal {
                    client_submission,
                    accepted_to,
                    ..
                } => {
                    if let Some(submission) = client_submission {
                        submission.reclaim();
                    }
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                }
                SessionCommand::FinishLocal { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::ReleaseLocal { .. } => {}
                SessionCommand::InspectLocalAccepted { .. } => {
                    panic!("unexpected local-acceptance probe in mock actor");
                }
                SessionCommand::SkillClient {
                    client_submission,
                    accepted_to,
                    respond_to,
                    ..
                } => {
                    client_submission.reclaim();
                    let _ = accepted_to.send(Err(chat::PromptInsertError::NotInserted));
                    let _ = respond_to.send(TurnOutcome::Cancelled);
                }
                _ => {}
            }
        }
        drop(held);
        drop(event_tx);
    });
    (
        SessionHandle::from_parts(
            cmd_tx,
            event_rx,
            "hang-skill".into(),
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/hang-skill.jsonl"),
            Arc::new(AtomicPermission::deny_by_default()),
        )
        .with_extensions(extensions),
        skills,
        prompts,
    )
}

#[tokio::test]
async fn hanging_skills_reload_still_handles_keyboard_ctrl_c_and_quit() {
    let (handle, _inject, reconnects, cancels) = spawn_hanging_reconnect_handle();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let (term_tx, term_rx) = terminal_event_channel();
    let mut view = RecordingView::new();
    let systems = view.systems.clone();
    let ticks = view.ticks.clone();
    let terminals = view.terminal_events.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            Some(term_rx),
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });

    input_tx
        .send(InputEvent::Line("/skills reload".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while reconnects.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("reload must be submitted before scan finishes");
    timeout(Duration::from_secs(2), async {
        loop {
            if systems
                .lock()
                .expect("systems")
                .iter()
                .any(|line| line.contains("reloading skills"))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("reload start must be visible while still hanging");

    let before_ticks = ticks.load(Ordering::SeqCst);
    term_tx
        .send(TerminalEventCapture::default().capture(
            crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('x'),
                crossterm::event::KeyModifiers::NONE,
            )),
            None,
        ))
        .unwrap();
    input_tx
        .send(InputEvent::Line("hello during reload".into()))
        .unwrap();
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while terminals.load(Ordering::SeqCst) < 1 || ticks.load(Ordering::SeqCst) <= before_ticks {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("keyboard, ticks, and ctrl-c must be handled before reload completes");
    assert_eq!(reconnects.load(Ordering::SeqCst), 1);
    assert!(
        cancels.load(Ordering::SeqCst) >= 1,
        "idle skills reload must be cancellable with Ctrl-C"
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("quit must not wait for hanging reload")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn resources_reload_notifications_follow_the_view_output_channel() {
    for hosted in [false, true] {
        for (result, message, kind) in [
            (
                Some(Ok("Nothing changed".into())),
                "Nothing changed",
                ToastKind::Info,
            ),
            (
                Some(Err("cannot reload resources".into())),
                "cannot reload resources",
                ToastKind::Danger,
            ),
            (
                Some(Ok("Reloaded: AGENTS.md (1) (partial errors: SKILL.md permission denied)".into())),
                "Reload partially failed: Reloaded: AGENTS.md (1) (partial errors: SKILL.md permission denied)",
                ToastKind::Danger,
            ),
            (None, "reload failed. Check config.toml and retry /reload.", ToastKind::Danger),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let handle =
                spawn_idle_handle_with_reload_result(dir.path().join("session.jsonl"), result);
            let events = handle.subscribe().unwrap();
            let (permission, asks_rx) = InteractivePermission::pair();
            let (input_tx, input_rx) = input_event_channel();
            let mut view = RecordingView::new();
            view.hosted = hosted;
            let systems = view.systems.clone();
            let toasts = view.toasts.clone();
            let kinds = view.toast_kinds.clone();
            let ui = tokio::spawn(async move {
                run_session_loop_with_factory(
                    handle,
                    events,
                    permission,
                    asks_rx,
                    input_rx,
                    None,
                    None,
                    test_sampler_config(),
                    test_wiring(),
                    hanging_factory(Arc::new(AtomicUsize::new(0))),
                    &mut view,
                )
                .await
            });
            input_tx.send(InputEvent::Line("/reload".into())).unwrap();
            timeout(Duration::from_secs(2), async {
                loop {
                    if systems.lock().unwrap().len() + toasts.lock().unwrap().len() >= 2 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("reload completion is reported");
            input_tx.send(InputEvent::Line("/exit".into())).unwrap();
            assert_eq!(
                timeout(Duration::from_secs(2), ui).await.unwrap().unwrap(),
                0
            );
            let expected = vec!["reloading resources".to_string(), message.to_string()];
            if hosted {
                assert!(
                    systems.lock().unwrap().is_empty(),
                    "TUI reload notices must not enter the conversation"
                );
                assert_eq!(*toasts.lock().unwrap(), expected);
                assert_eq!(*kinds.lock().unwrap(), [ToastKind::Info, kind]);
            } else {
                assert_eq!(*systems.lock().unwrap(), expected);
                assert!(
                    toasts.lock().unwrap().is_empty(),
                    "plain output must retain both reload notices"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resources_reload_applies_active_provider_to_next_request_and_keeps_last_good_route() {
    use clap::Parser;
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let config = format!(
        r#"
model = "relay/team/current"
[[providers]]
id = "relay"
base_url = "{}/old"
api = "chat_completions"
auth = "none"
model_discovery = false
headers = {{ "User-Agent" = "test/old" }}
models = [
    {{ id = "team/current", context_window = 96000, reasoning = false }},
    {{ id = "other" }},
    {{ id = "new-small" }},
]
[small_model]
provider = "relay"
model = "other"
"#,
        server.uri()
    );
    std::fs::write(&path, &config).unwrap();
    let cli = crate::Cli::try_parse_from(["tandrio"]).unwrap();
    let cfg = crate::load_config_from_path(&cli, &crate::EnvSnapshot::default(), &path).unwrap();
    let wiring = crate::session_wiring_from_app_config(
        &cfg,
        dir.path(),
        ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
    )
    .unwrap();
    let sampler =
        shell::sampler_config_from_route(wiring.routing().active_route.as_ref().unwrap(), 85)
            .unwrap();
    let memory = crate::session_ui::RouteMemory::from_wiring(&wiring, &sampler);
    let session = dir.path().join("session.jsonl");
    std::fs::write(&session, "").unwrap();
    let handle = AgentHost::new_session(
        dir.path().into(),
        sampler.clone(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(session),
        wiring,
    )
    .await
    .unwrap();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    view.hosted = true;
    let toasts = view.toasts.clone();
    let systems = view.systems.clone();
    let ended = view.turn_ended.clone();
    let config_path = path.clone();
    let route_memory = memory.clone();
    let ui = tokio::spawn(async move {
        crate::session_ui::run_session_loop_with_max_turns(
            handle,
            events,
            permission,
            asks_rx,
            Some(input_rx),
            None,
            None,
            sampler,
            None,
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            Some(config_path),
            FollowUpBehavior::Queue,
            None,
            None,
            Arc::new(AtomicU8::new(85)),
            ThemePreference::Oscura,
            RunEditCards::Expanded,
            ShowTimestamps::On,
            route_memory,
            Some(cfg.catalog),
            None,
            crate::WorktreeConfig::default(),
            Vec::new(),
            &mut view,
        )
        .await
    });

    assert!(
        matches!(memory.small_model(), shell::SmallModelRoute::Available(route) if route.model_id == "other")
    );
    let updated = config
        .replace("model = \"other\"", "model = \"new-small\"")
        .replace("/old", "/new")
        .replace("96000", "128000")
        .replace("relay/team/current", "relay/other");
    let reasoning_only = updated.replace(
        "reasoning = false",
        r#"reasoning = true, thinking_level_map = { low = "low" }"#,
    );
    let removed = updated
        .replace("team/current", "replacement")
        .replace("new-small", "replacement-small")
        .replace("/new", "/uncommitted");
    let cleared = updated.split_once("[small_model]").unwrap().0;
    let invalid = updated.replace("model = \"new-small\"", "model = \"unknown-small\"");
    for (text, notice, expected_reasoning, expected_small) in [
        (updated.as_str(), "providers and models", false, true),
        // Keep the main route unchanged while only the auxiliary selection changes.
        (cleared, "providers and models", false, false),
        (updated.as_str(), "providers and models", false, true),
        (invalid.as_str(), "providers and models", false, false),
        (reasoning_only.as_str(), "providers and models", true, true),
        ("[[broken", "config.toml", true, true),
        (
            removed.as_str(),
            "current model missing. Use /model to select another model.",
            true,
            true,
        ),
    ] {
        std::fs::write(&path, text).unwrap();
        toasts.lock().unwrap().clear();
        input_tx.send(InputEvent::Line("/reload".into())).unwrap();
        wait_until(
            || {
                toasts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|message| message.contains(notice))
            },
            notice,
        )
        .await;
        if expected_small {
            let shell::SmallModelRoute::Available(small) = memory.small_model() else {
                panic!("expected configured auxiliary model")
            };
            assert_eq!(small.route_name, "relay");
            assert_eq!(small.model_id, "new-small");
            assert!(small.endpoint.base_url.ends_with("/new"));
        } else {
            assert!(matches!(
                memory.small_model(),
                shell::SmallModelRoute::Unconfigured
            ));
        }
        let live = memory.live.lock().unwrap();
        assert_eq!(live.route_name, "relay");
        assert_eq!(live.model_id, "team/current");
        assert_eq!(live.endpoint.context_window, 128000);
        assert_eq!(live.reasoning, expected_reasoning);
    }
    assert!(memory
        .routes()
        .iter()
        .any(|route| route.model_id == "new-small"));
    input_tx.send(InputEvent::Line("/status".into())).unwrap();
    wait_until(
        || {
            systems
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.ends_with("relay/new-small"))
        },
        "retained small model in /status",
    )
    .await;
    input_tx.send(InputEvent::Line("hello".into())).unwrap();
    wait_until(|| ended.load(Ordering::SeqCst) == 1, "HTTP turn").await;
    // Auto-title uses the actor's live auxiliary slot, independently of
    // the UI snapshot and RouteMemory.
    timeout(Duration::from_secs(5), async {
        loop {
            if server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| {
                    request.url.path() == "/new/chat/completions"
                        && request.body_json::<serde_json::Value>().unwrap()["model"] == "new-small"
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("auto-title retained the previous small route");
    let requests = server.received_requests().await.unwrap();
    let request = requests
        .iter()
        .find(|request| {
            let body = request.body_json::<serde_json::Value>().unwrap();
            body["stream"] == true
                && body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|message| message["role"] == "user" && message["content"] == "hello")
        })
        .expect("streaming user turn");
    assert_eq!(request.url.path(), "/new/chat/completions");
    assert_eq!(request.headers["user-agent"], "test/new");
    assert_eq!(
        request.body_json::<serde_json::Value>().unwrap()["model"],
        "team/current"
    );
    input_tx.send(InputEvent::Line("/model".into())).unwrap();
    wait_until(
        || {
            memory
                .routes()
                .iter()
                .any(|route| route.model_id == "replacement")
        },
        "picker offers replacements",
    )
    .await;
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), ui).await.unwrap().unwrap(),
        0
    );
}

#[tokio::test]
async fn resources_reload_busy_preserves_the_pending_receiver_and_output_channel() {
    for hosted in [false, true] {
        let mut rt = test_runtime();
        let (_tx, rx) = oneshot::channel();
        rt.reload_rx = Some(rx);
        let mut view = RecordingView::new();
        view.hosted = hosted;
        rt.handle_line("/reload".into(), &mut view).await;
        assert!(matches!(
            rt.reload_rx.as_mut().unwrap().try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        if hosted {
            assert!(view.systems.lock().unwrap().is_empty());
            assert_eq!(
                *view.toasts.lock().unwrap(),
                ["Session busy. Wait for the current operation to finish and retry."]
            );
            assert_eq!(*view.toast_kinds.lock().unwrap(), [ToastKind::Danger]);
        } else {
            assert_eq!(
                *view.systems.lock().unwrap(),
                ["Session busy. Wait for the current operation to finish and retry."]
            );
            assert!(view.toasts.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn hanging_skills_reload_second_submit_is_busy() {
    let (handle, _inject, reconnects, _cancels) = spawn_hanging_reconnect_handle();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let systems = view.systems.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });

    input_tx.send(InputEvent::SkillsReload).unwrap();
    timeout(Duration::from_secs(2), async {
        while reconnects.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("first reload must be submitted");
    timeout(Duration::from_secs(2), async {
        loop {
            if systems
                .lock()
                .expect("systems")
                .iter()
                .any(|line| line.contains("reloading skills"))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("reload start must be visible");

    input_tx.send(InputEvent::SkillsReload).unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if systems
                .lock()
                .expect("systems")
                .iter()
                .any(|line| line.contains("busy"))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("in-flight skills_rx must report busy");
    assert_eq!(
        reconnects.load(Ordering::SeqCst),
        1,
        "second reload must not overwrite the in-flight oneshot"
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("quit must not wait for hanging reload")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn hanging_skill_submit_still_handles_next_prompt_cancel_and_quit() {
    let (handle, skills, prompts) = spawn_hanging_skill_handle();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let (term_tx, term_rx) = terminal_event_channel();
    let mut view = RecordingView::new();
    let ticks = view.ticks.clone();
    let terminals = view.terminal_events.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            Some(term_rx),
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });

    input_tx
        .send(InputEvent::Line("/skills review src".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while skills.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("skill submit must be accepted while load hangs");

    let before_ticks = ticks.load(Ordering::SeqCst);
    term_tx
        .send(TerminalEventCapture::default().capture(
            crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('x'),
                crossterm::event::KeyModifiers::NONE,
            )),
            None,
        ))
        .unwrap();
    input_tx
        .send(InputEvent::Line("next prompt while loading".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while prompts.load(Ordering::SeqCst) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("next prompt must be accepted while skill load hangs");
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while terminals.load(Ordering::SeqCst) < 1 || ticks.load(Ordering::SeqCst) <= before_ticks {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("keyboard, ticks, and ctrl-c must be handled before skill load completes");
    assert_eq!(skills.load(Ordering::SeqCst), 1);

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("quit must not wait for hanging skill load")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn mcps_lists_without_single_line_dump() {
    let (handle, _inject, _, _) = spawn_hanging_reconnect_handle();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let systems = view.systems.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });

    input_tx.send(InputEvent::Line("/mcps".into())).unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            let lines = systems.lock().expect("systems").join("\n");
            if lines.contains("No MCP servers configured") {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("mcps fallback table");
    let lines = systems.lock().expect("systems").join("\n");
    assert!(lines.contains("No MCP servers configured"), "{lines}");
    assert!(lines.contains("[mcp_servers.<name>]"), "{lines}");

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn skills_unknown_does_not_echo_user() {
    let (handle, _inject, _, _) = spawn_hanging_reconnect_handle();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let systems = view.systems.clone();
    let turn_ended = view.turn_ended.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });

    input_tx
        .send(InputEvent::Line("/skills nosuch".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if systems
                .lock()
                .expect("systems")
                .iter()
                .any(|line| line.contains("unknown skill: nosuch"))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("unknown skill must be reported without submitting a turn");
    assert_eq!(turn_ended.load(Ordering::SeqCst), 0);
    let lines = systems.lock().expect("systems").join("\n");
    assert!(lines.contains("unknown skill: nosuch"), "{lines}");

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn skill_command_prints_migration_hint() {
    let (handle, _inject, _, _) = spawn_hanging_reconnect_handle();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let systems = view.systems.clone();
    let turn_ended = view.turn_ended.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });

    input_tx
        .send(InputEvent::Line("/skill review".into()))
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if systems
                .lock()
                .expect("systems")
                .iter()
                .any(|line| line.contains("use /skills <name> [args] or /<name>"))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("deleted /skill must print the migration hint");
    let lines = systems.lock().expect("systems").join("\n");
    assert!(
        lines.contains("use /skills <name> [args] or /<name>"),
        "{lines}"
    );
    assert_eq!(turn_ended.load(Ordering::SeqCst), 0);

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[test]
fn settings_process_catalog_includes_override_provider() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        r#"
[[providers]]
id = "openai"
base_url = "https://named.example/v1"
api_key = "named-key"

[[providers.models]]
id = "gpt-5"
"#,
    )
    .unwrap();
    let mut rt = runtime_at(path.as_path());
    rt.route_memory.endpoint_inputs.base_url = Some("https://override.example/v1".into());
    rt.route_memory.endpoint_inputs.env_api_key = Some("snapshot-key".into());
    rt.status.model = "session-model".into();
    let mut view = RecordingView::new();
    show_settings(&mut rt, &mut view);
    assert!(rt
        .startup_choices
        .iter()
        .any(|id| id.label() == "gpt-5 [default]"));
    assert!(rt
        .startup_choices
        .iter()
        .any(|id| id.label() == "gpt-5 [openai]"));
    assert_eq!(rt.startup_model.label(), "gpt-5 [default]");
    assert_eq!(rt.status.model, "session-model");
    assert!(!std::fs::read_to_string(&path).unwrap().contains("override"));
}

#[test]
fn settings_process_catalog_uses_startup_model_override() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "api_key = \"file-key\"\nmodel = \"gpt-5\"\n").unwrap();
    let mut rt = runtime_at(path.as_path());
    rt.route_memory.endpoint_inputs.model = Some("gpt-5-mini".into());
    rt.status.model = "session-model".into();
    let mut view = RecordingView::new();
    show_settings(&mut rt, &mut view);
    assert_eq!(startup_labels(&rt), vec!["gpt-5", "gpt-5-mini"]);
    assert_eq!(rt.startup_model.label(), "gpt-5");
    assert_eq!(rt.status.model, "session-model");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "api_key = \"file-key\"\nmodel = \"gpt-5\"\n"
    );
}

#[test]
fn settings_null_view_does_not_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = \"gpt-5\"\n").unwrap();
    let mut rt = runtime_at(path.as_path());
    let mut view = RecordingView::new();
    show_settings(&mut rt, &mut view);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "model = \"gpt-5\"\n"
    );
    let systems = view.systems.lock().expect("systems");
    assert!(systems.iter().any(|line| line == "settings require a TUI"));
}

#[test]
fn settings_permission_cycle_is_exclusive_and_session_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = \"gpt-5\"\n").unwrap();
    let mut rt = runtime_at(path.as_path());
    let mut view = RecordingView::new();
    apply_setting_cycle(&mut rt, SettingId::Permission, &mut view);
    assert!(
        rt.permission.accept_edits() && !rt.permission.bypass() && !rt.permission.auto_approve()
    );
    apply_setting_cycle(&mut rt, SettingId::Permission, &mut view);
    assert!(
        rt.permission.auto_approve() && !rt.permission.bypass() && !rt.permission.accept_edits()
    );
    apply_setting_cycle(&mut rt, SettingId::Permission, &mut view);
    assert!(
        rt.permission.bypass() && !rt.permission.accept_edits() && !rt.permission.auto_approve()
    );
    apply_setting_cycle(&mut rt, SettingId::Permission, &mut view);
    assert!(
        !rt.permission.bypass() && !rt.permission.accept_edits() && !rt.permission.auto_approve()
    );
    assert!(!std::fs::read_to_string(&path)
        .unwrap()
        .contains("permission"));
}

#[test]
fn settings_follow_up_persists_and_updates_live_route() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = \"gpt-5\"\n").unwrap();
    let mut rt = runtime_at(path.as_path());
    rt.running_key = Some(TurnKey {
        prompt_id: "prior".into(),
        generation: 1,
    });
    let mut view = RecordingView::new();
    apply_setting_cycle(&mut rt, SettingId::FollowUp, &mut view);
    assert_eq!(rt.follow_up, FollowUpBehavior::Queue);
    assert_eq!(rt.route_for_submit(rt.follow_up), FollowUpRoute::Queue);
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("follow_up_behavior = \"queue\""));
}

#[test]
fn settings_startup_checkmark_matches_launch_with_omitted_or_routed_model() {
    use clap::Parser;

    let providers = r#"[[providers]]
id = "p"
api_key = "test"
base_url = "https://p.example/v1"
models = [{ id = "only-p" }]
[[providers]]
id = "q"
auth = "none"
base_url = "https://q.example/v1"
models = [{ id = "only-q" }]
"#;
    let cli = crate::Cli::try_parse_from(["tandrio"]).unwrap();
    for selection in ["", "provider = \"q\"\n", "model = \"q/only-q\"\n"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, format!("{selection}{providers}")).unwrap();
        let launch =
            crate::config::load_config_from_path(&cli, &crate::EnvSnapshot::default(), &path)
                .unwrap();
        let mut rt = runtime_at(&path);
        show_settings(&mut rt, &mut RecordingView::new());
        assert_eq!(startup_labels(&rt), ["only-p [p]", "only-q [q]"]);
        assert_eq!(rt.startup_model.model_id, launch.model);
        assert_eq!(rt.startup_model.provider.as_ref(), Some(&launch.route_name));
    }
}

#[tokio::test]
async fn settings_startup_literal_default_prefix_round_trips_with_env_credentials() {
    use crate::tui::test_support::{key, key_code, key_enter};
    use clap::Parser;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "model = \"first\"\nmodels = [{ id = \"first\" }, { id = \"default/extra\" }]\n",
    )
    .unwrap();
    let mut rt = runtime_at(&path);
    rt.route_memory.endpoint_inputs.env_api_key = Some("snapshot-key".into());
    rt.route_memory.endpoint_inputs.model = Some("first".into());
    let mut view = TuiView::headless_for_test(84, 24);
    show_settings(&mut rt, &mut view);
    for ch in "/startup".chars() {
        view.handle_crossterm(key(ch));
    }
    view.handle_crossterm(key_code(KeyCode::Down));
    view.handle_crossterm(key_enter());
    view.handle_crossterm(key_code(KeyCode::End));
    view.draw().unwrap();
    let choice = view.handle_crossterm(key_enter()).unwrap();
    rt.dispatch_input(choice, &mut view).await;
    view.draw().unwrap();
    assert!(view.test_backend().to_string().contains("✓ default/extra"));
    let saved = std::fs::read_to_string(&path).unwrap();
    let doc: toml::Value = saved.parse().unwrap();
    assert_eq!(doc["provider"].as_str(), Some("default"));
    assert_eq!(doc["model"].as_str(), Some("default/extra"));
    assert!(!saved.contains("snapshot-key"));
    let cli = crate::Cli::try_parse_from(["tandrio"]).unwrap();
    let env = rt.route_memory.endpoint_inputs.env();
    let launch = crate::config::load_config(&cli, &env, Some(&saved)).unwrap();
    assert_eq!(launch.route_name, "default");
    assert_eq!(launch.model, "default/extra");
    show_settings(&mut rt, &mut RecordingView::new());
    assert_eq!(rt.startup_model.model_id, launch.model);
    assert_eq!(rt.startup_choices.len(), 2);
}

#[tokio::test]
async fn settings_startup_rechecks_target_credentials_and_accepts_no_auth() {
    use crate::settings_menu::SettingChoice;
    use clap::Parser;

    let config = r#"model = "only-p"
provider = "p"
[[providers]]
id = "p"
api_key = "test"
base_url = "https://p.example/v1"
models = [{ id = "only-p" }]
[[providers]]
id = "q"
api_key = "remove-me"
base_url = "https://q.example/v1"
models = [{ id = "only-q" }]
"#;
    let cli = crate::Cli::try_parse_from(["tandrio"]).unwrap();
    for (auth, expected) in [("", "p"), ("auth = \"none\"", "q")] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, config).unwrap();
        let mut rt = runtime_at(&path);
        let mut view = RecordingView::new();
        show_settings(&mut rt, &mut view);
        assert_eq!(startup_labels(&rt), ["only-p [p]", "only-q [q]"]);
        let choice = SettingChoice::StartupModel(rt.startup_choices[1].clone());
        let changed = config.replace("api_key = \"remove-me\"", auth);
        std::fs::write(&path, &changed).unwrap();
        rt.dispatch_input(InputEvent::SelectSetting(choice), &mut view)
            .await;
        let saved = std::fs::read_to_string(&path).unwrap();
        if auth.is_empty() {
            assert_eq!(saved, changed);
            assert_eq!(startup_labels(&rt), ["only-p [p]"]);
        }
        let launch =
            crate::config::load_config(&cli, &crate::EnvSnapshot::default(), Some(&saved)).unwrap();
        assert_eq!(launch.route_name, expected);
        assert_eq!(launch.model, format!("only-{expected}"));
        assert_eq!(rt.startup_model.provider.as_deref(), Some(expected));
        assert_eq!(rt.startup_model.model_id, launch.model);
    }
}

#[test]
fn settings_implicit_only_startup_model_removes_provider_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "provider = \"openai\"\nmodel = \"gpt-5\"\napi_key = \"test-key\"\n\n[[models]]\nid = \"gpt-5\"\n\n[[models]]\nid = \"gpt-5-mini\"\n",
    )
    .unwrap();
    let mut rt = runtime_at(path.as_path());
    rt.status.model = "session-model".into();
    let mut view = RecordingView::new();
    show_settings(&mut rt, &mut view);
    apply_setting_cycle(&mut rt, SettingId::StartupModel, &mut view);
    assert_eq!(rt.status.model, "session-model");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("model = \"gpt-5-mini\""),
        "cycle must write the next bare model: {text}"
    );
    assert!(
        !text.contains("provider"),
        "implicit-only startup model must remove provider: {text}"
    );
}

#[tokio::test]
async fn settings_theme_picker_retries_failed_writes_and_keeps_the_last_saved_theme() {
    use crate::tui::test_support::{key, key_code, key_enter};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "theme = \"oscura\"\n").unwrap();
    let mut rt = runtime_at(&path);
    let mut view = TuiView::headless_for_test(90, 24);
    show_settings(&mut rt, &mut view);
    for ch in "/theme".chars() {
        view.handle_crossterm(key(ch));
    }
    view.handle_crossterm(key_code(KeyCode::Down));
    view.handle_crossterm(key_enter());
    view.handle_crossterm(key_code(KeyCode::End));
    rt.config_path = None;
    let choice = view.handle_crossterm(key_enter()).unwrap();
    rt.dispatch_input(choice, &mut view).await;
    view.draw().unwrap();
    let screen = view.test_backend().to_string();
    assert!(
        screen.contains("Settings · Theme") && screen.contains("✓ oscura"),
        "{screen}"
    );
    assert!(screen.contains("missing config path"), "{screen}");
    assert_eq!(rt.theme, ThemePreference::Oscura);

    rt.config_path = Some(path.clone());
    let retry = view.handle_crossterm(key_enter()).unwrap();
    rt.dispatch_input(retry, &mut view).await;
    view.draw().unwrap();
    let screen = view.test_backend().to_string();
    assert!(
        screen.contains("Settings · Theme") && screen.contains("✓ kitty-pink"),
        "{screen}"
    );
    assert!(
        screen.contains("Saved to config") && !screen.contains("missing config path"),
        "{screen}"
    );
    assert_eq!(view.handle_crossterm(key_enter()), None);
    view.handle_crossterm(key_code(KeyCode::Home));
    view.handle_crossterm(key_code(KeyCode::Left));
    view.draw().unwrap();
    let screen = view.test_backend().to_string();
    assert!(
        !screen.contains("Settings · Theme") && screen.contains("kitty-pink"),
        "{screen}"
    );
    assert_eq!(rt.theme, ThemePreference::KittyPink);
    assert!(std::fs::read_to_string(path)
        .unwrap()
        .contains("theme = \"kitty-pink\""));
    view.overlay(OverlayCommand::Open(OverlayOpen::Status { lines: vec![] }));
    view.draw().unwrap();
    let history = view.test_backend().to_string();
    assert!(
        history.contains("missing config path") && history.contains("Saved to config"),
        "{history}"
    );
}

#[tokio::test]
async fn settings_save_does_not_replace_another_operations_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "theme = \"oscura\"\n").unwrap();
    let mut rt = runtime_at(&path);
    let mut view = TuiView::headless_for_test(90, 24);
    show_settings(&mut rt, &mut view);
    rt.config_path = None;
    apply_setting_cycle(&mut rt, SettingId::Theme, &mut view);
    rt.config_path = Some(path);
    apply_setting_cycle(&mut rt, SettingId::Timestamps, &mut view);
    view.draw().unwrap();
    assert!(view
        .test_backend()
        .to_string()
        .contains("missing config path"));
    view.toast(
        "Clipboard failed",
        Duration::from_secs(6),
        ToastKind::Danger,
    );
    apply_setting_cycle(&mut rt, SettingId::Theme, &mut view);
    view.draw().unwrap();
    assert!(view.test_backend().to_string().contains("Clipboard failed"));
}

async fn check_settings_theme_pointer_after_back(redraw: bool, wheel: bool) {
    use crate::tui::test_support::{key, key_code, key_enter};
    use crossterm::event::{Event, MouseButton, MouseEvent, MouseEventKind};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let config = "theme = \"oscura\"\nshow_timestamps = \"on\"\n";
    std::fs::write(&path, config).unwrap();
    let mut rt = runtime_at(&path);
    let mut view = TuiView::headless_for_test(84, 24);
    show_settings(&mut rt, &mut view);
    for ch in "/appearance".chars() {
        view.handle_crossterm(key(ch));
    }
    for _ in 0..3 {
        view.handle_crossterm(key_code(KeyCode::Down));
    }
    view.draw().unwrap();
    let row_of = |view: &TuiView, label: &str| {
        let screen = view.test_backend().to_string();
        screen
            .lines()
            .position(|line| line.contains(label))
            .unwrap_or_else(|| panic!("missing {label} in {screen}")) as u16
    };
    let timestamps = row_of(&view, "Timestamps");
    view.handle_crossterm(key_enter());
    view.draw().unwrap();
    assert!(view.test_backend().to_string().contains("Settings · Theme"));

    // Before redraw the old hit index points at Timestamps. After redraw
    // the same screen position as kitty-pink now belongs to Timestamps.
    let row = row_of(&view, if redraw { "kitty-pink" } else { "paper" });
    let pointer = |view: &mut TuiView, row, captured_at| {
        let kinds: &[_] = if wheel {
            &[MouseEventKind::ScrollUp]
        } else {
            &[
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ]
        };
        for &kind in kinds {
            let event = Event::Mouse(MouseEvent {
                kind,
                column: 16,
                row,
                modifiers: KeyModifiers::NONE,
            });
            assert_eq!(view.handle_crossterm_at(event, captured_at), None);
        }
    };
    let captured = std::time::Instant::now();
    view.handle_crossterm_at(key_code(KeyCode::Left), captured);
    if redraw {
        view.draw().unwrap();
        assert_eq!(row, row_of(&view, "Timestamps"));
    }
    pointer(&mut view, row, captured);
    if let Some(input) = view.handle_crossterm_at(key_enter(), captured) {
        rt.dispatch_input(input, &mut view).await;
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), config);
    assert_eq!(rt.show_timestamps, ShowTimestamps::On);
    view.draw().unwrap();
    assert!(view.test_backend().to_string().contains("Settings · Theme"));

    view.handle_crossterm(key_code(KeyCode::Left));
    view.draw().unwrap();
    pointer(&mut view, timestamps, std::time::Instant::now());
    let toggle = view.handle_crossterm(key_enter()).unwrap();
    rt.dispatch_input(toggle, &mut view).await;
    assert_eq!(rt.show_timestamps, ShowTimestamps::Off);
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("show_timestamps = \"off\""));
}

#[tokio::test]
async fn settings_rejects_theme_click_before_parent_redraw() {
    check_settings_theme_pointer_after_back(false, false).await;
}

#[tokio::test]
async fn settings_rejects_theme_click_captured_before_parent_redraw() {
    check_settings_theme_pointer_after_back(true, false).await;
}

#[tokio::test]
async fn settings_only_fresh_parent_wheel_can_change_timestamps_after_back() {
    for redraw in [false, true] {
        check_settings_theme_pointer_after_back(redraw, true).await;
    }
}

fn settings_with_named_model_selected(path: &std::path::Path) -> (SessionRuntime, TuiView) {
    use crate::tui::test_support::{key, key_code, key_enter};

    let config = r#"model = "demo"
[[providers]]
id = "p"
base_url = "https://p.example/v1"
api_key = "test-key"
[[providers.models]]
id = "demo"
[[providers.models]]
id = "extra"
"#;
    std::fs::write(path, config).unwrap();
    let mut rt = runtime_at(path);
    let mut view = TuiView::headless_for_test(84, 24);
    show_settings(&mut rt, &mut view);
    assert_eq!(startup_labels(&rt), ["demo [p]", "extra [p]"]);
    for ch in "/startup".chars() {
        view.handle_crossterm(key(ch));
    }
    view.handle_crossterm(key_code(KeyCode::Down));
    view.handle_crossterm(key_enter());
    view.handle_crossterm(key_code(KeyCode::Down));
    view.draw().unwrap();
    assert!(view.test_backend().to_string().contains("✓ demo [p]"));
    (rt, view)
}

#[tokio::test]
async fn settings_startup_refresh_drops_same_label_with_different_identity() {
    use crate::tui::test_support::{key_code, key_enter};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let (mut rt, mut view) = settings_with_named_model_selected(&path);
    // Both labels remain identical, but they are now literal implicit model IDs.
    let changed = r#"api_key = "test-key"
model = "demo [p]"
[[models]]
id = "demo [p]"
[[models]]
id = "extra [p]"
"#;
    std::fs::write(&path, changed).unwrap();
    let captured = std::time::Instant::now();
    let choice = view.handle_crossterm_at(key_enter(), captured).unwrap();
    rt.dispatch_input(choice, &mut view).await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
    view.draw().unwrap();
    assert!(view.test_backend().to_string().contains("✓ demo [p]"));
    if let Some(retry) = view.handle_crossterm(key_enter()) {
        rt.dispatch_input(retry, &mut view).await;
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
    for event in [key_code(KeyCode::End), key_enter()] {
        assert_eq!(view.handle_crossterm_at(event, captured), None);
    }
    assert_eq!(view.handle_crossterm(key_enter()), None);

    view.handle_crossterm(key_code(KeyCode::End));
    let fresh = view.handle_crossterm(key_enter()).unwrap();
    rt.dispatch_input(fresh, &mut view).await;
    let saved: toml::Value = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(saved["model"].as_str(), Some("extra [p]"));
    assert!(saved.get("provider").is_none());
    view.draw().unwrap();
    assert!(view.test_backend().to_string().contains("✓ extra [p]"));
}

#[tokio::test]
async fn settings_startup_checkmark_tracks_the_saved_pair_with_duplicate_labels() {
    use crate::tui::test_support::{key, key_code, key_enter};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    // The old bare model ID is also the label of the newly available provider model.
    std::fs::write(
        &path,
        r#"model = "extra [p]"
[[providers]]
id = "p"
base_url = "https://p.example/v1"
api_key = "test-key"
[[providers.models]]
id = "extra"
"#,
    )
    .unwrap();
    let mut rt = runtime_at(&path);
    let mut view = TuiView::headless_for_test(84, 24);
    show_settings(&mut rt, &mut view);
    for ch in "/startup".chars() {
        view.handle_crossterm(key(ch));
    }
    view.handle_crossterm(key_code(KeyCode::Down));
    view.handle_crossterm(key_enter());
    view.handle_crossterm(key_code(KeyCode::End));
    view.draw().unwrap();
    let choice = view.handle_crossterm(key_enter()).unwrap();
    rt.dispatch_input(choice, &mut view).await;
    view.draw().unwrap();
    let saved: toml::Value = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(saved["model"].as_str(), Some("extra"));
    assert_eq!(saved["provider"].as_str(), Some("p"));
    let screen = view.test_backend().to_string();
    let marks: Vec<_> = screen
        .lines()
        .filter(|line| line.contains("extra [p]"))
        .map(|line| line.contains('✓'))
        .collect();
    assert_eq!(marks, [false, true], "{screen}");
    assert!(screen.contains("extra [p] (no provider)"), "{screen}");
}

#[tokio::test]
async fn settings_startup_retry_restores_named_model_in_one_press() {
    use crate::tui::test_support::key_enter;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let backup = dir.path().join("config.bak");
    let (mut rt, mut view) = settings_with_named_model_selected(&path);
    std::fs::rename(&path, &backup).unwrap();
    let choice = view.handle_crossterm(key_enter()).unwrap();
    rt.dispatch_input(choice, &mut view).await;
    assert!(!path.exists());
    view.draw().unwrap();
    assert!(view.test_backend().to_string().contains("extra [p]"));

    std::fs::rename(&backup, &path).unwrap();
    let retry = view.handle_crossterm(key_enter()).unwrap();
    rt.dispatch_input(retry, &mut view).await;
    let saved: toml::Value = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(saved["model"].as_str(), Some("extra"));
    assert_eq!(saved["provider"].as_str(), Some("p"));
    assert_eq!(rt.startup_model.label(), "extra [p]");
    view.draw().unwrap();
    let screen = view.test_backend().to_string();
    assert!(
        screen.contains("✓ extra [p]") && screen.contains("Saved to config"),
        "{screen}"
    );
}

#[tokio::test]
async fn startup_catalog_refresh_requires_fresh_navigation_before_writing() {
    use crate::tui::test_support::{key, key_code, key_enter};
    for redraw in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config = "api_key = \"test-key\"\nmodel = \"first\"\n[[models]]\nid = \"first\"\n[[models]]\nid = \"second\"\n";
        std::fs::write(&path, config).unwrap();
        let mut rt = runtime_at(&path);
        let mut view = TuiView::headless_for_test(84, 24);
        show_settings(&mut rt, &mut view);
        for ch in "/startup".chars() {
            view.handle_crossterm(key(ch));
        }
        view.handle_crossterm(key_code(KeyCode::Down));
        view.handle_crossterm(key_enter());
        view.handle_crossterm(key_code(KeyCode::Down));
        view.draw().unwrap();
        let changed = config.replace("second", "replacement");
        std::fs::write(&path, &changed).unwrap();
        let queued = std::time::Instant::now();
        let choice = view.handle_crossterm_at(key_enter(), queued).unwrap();
        rt.dispatch_input(choice, &mut view).await;
        if redraw {
            view.draw().unwrap();
        }
        for event in [key_code(KeyCode::Up), key_enter()] {
            if let Some(input) = view.handle_crossterm_at(event, queued) {
                rt.dispatch_input(input, &mut view).await;
            }
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
        view.draw().unwrap();
        assert!(view.test_backend().to_string().contains("✓ first"));
        view.handle_crossterm(key_code(KeyCode::Up));
        let fresh = view.handle_crossterm(key_enter()).unwrap();
        rt.dispatch_input(fresh, &mut view).await;
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("model = \"replacement\""));
    }
}

#[tokio::test]
async fn startup_catalog_refresh_survives_leaving_and_reopening_picker() {
    use crate::tui::test_support::{key_code, key_enter};

    for redraw in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let (mut rt, mut view) = settings_with_named_model_selected(&path);
        let changed = std::fs::read_to_string(&path)
            .unwrap()
            .replace("extra", "replacement");
        std::fs::write(&path, &changed).unwrap();
        let queued = std::time::Instant::now();
        for event in [
            key_enter(),
            key_code(KeyCode::Left),
            key_enter(),
            key_code(KeyCode::Down),
            key_enter(),
        ] {
            if let Some(input) = view.handle_crossterm_at(event, queued) {
                rt.dispatch_input(input, &mut view).await;
            }
            if redraw {
                view.draw().unwrap();
            }
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
        view.draw().unwrap();
        assert!(view.test_backend().to_string().contains("✓ demo [p]"));
        view.handle_crossterm(key_code(KeyCode::Down));
        let fresh = view.handle_crossterm(key_enter()).unwrap();
        rt.dispatch_input(fresh, &mut view).await;
        assert_eq!(rt.startup_model.label(), "replacement [p]");
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("model = \"replacement\""));
    }
}

#[tokio::test]
async fn settings_picker_applies_exact_value_and_ignores_stale_model_choices() {
    use crate::settings_menu::SettingChoice;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "api_key = \"test-key\"\nmodel = \"first\"\n[[models]]\nid = \"first\"\n[[models]]\nid = \"second\"\n[[models]]\nid = \"third\"\n").unwrap();
    let mut rt = runtime_at(&path);

    rt.status.model = "live".into();
    let mut view = RecordingView::new();
    show_settings(&mut rt, &mut view);
    assert_eq!(startup_labels(&rt), ["first", "second", "third"]);
    for choice in [
        SettingChoice::StartupModel("third".into()),
        SettingChoice::Threshold(70),
        SettingChoice::Theme(crate::ThemePreference::KittyPink),
    ] {
        rt.dispatch_input(InputEvent::SelectSetting(choice), &mut view)
            .await;
    }
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("model = \"third\""), "{saved}");
    assert!(saved.contains("auto_compact_threshold_percent = 70"));
    assert!(saved.contains("theme = \"kitty-pink\""));
    assert_eq!(rt.status.model, "live");
    let saved = saved.replace("[[models]]\nid = \"second\"\n", "");
    std::fs::write(&path, &saved).unwrap();
    assert!(rt.startup_choices.iter().any(|s| s.model_id == "second"));
    rt.dispatch_input(
        InputEvent::SelectSetting(SettingChoice::StartupModel("second".into())),
        &mut view,
    )
    .await;
    assert_eq!(rt.startup_model.label(), "third");
    assert!(!rt.startup_choices.iter().any(|s| s.model_id == "second"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), saved);
}

#[tokio::test]
async fn settings_recheck_provider_even_when_another_provider_keeps_the_model() {
    use crate::settings_menu::SettingChoice;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let keep = r#"model = "shared"
provider = "one"
[[providers]]
id = "one"
base_url = "https://one.example/v1"
api_key = "example"
[[providers.models]]
id = "shared"
"#;
    let removed = r#"[[providers]]
id = "two"
base_url = "https://two.example/v1"
api_key = "example"
[[providers.models]]
id = "shared"
"#;
    std::fs::write(&path, format!("{keep}{removed}")).unwrap();
    let mut rt = runtime_at(&path);
    let mut view = RecordingView::new();
    show_settings(&mut rt, &mut view);
    let choice = rt
        .startup_choices
        .iter()
        .find(|write| write.provider.as_deref() == Some("two"))
        .unwrap()
        .clone();
    std::fs::write(&path, keep).unwrap();
    rt.dispatch_input(
        InputEvent::SelectSetting(SettingChoice::StartupModel(choice)),
        &mut view,
    )
    .await;
    assert!(!rt
        .startup_choices
        .iter()
        .any(|choice| choice.provider.as_deref() == Some("two")));
    assert_eq!(std::fs::read_to_string(path).unwrap(), keep);
}

#[test]
fn settings_startup_model_writes_file_and_leaves_session_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "api_key = \"test-key\"\nmodel = \"gpt-5\"\n\n[[models]]\nid = \"gpt-5\"\n\n[[models]]\nid = \"gpt-5-mini\"\n",
    )
    .unwrap();
    let mut rt = runtime_at(path.as_path());
    rt.status.model = "session-model".into();
    rt.startup_choices = vec!["gpt-5".into(), "gpt-5-mini".into()];
    let mut view = RecordingView::new();
    apply_setting_cycle(&mut rt, SettingId::StartupModel, &mut view);
    assert_eq!(rt.startup_model.label(), "gpt-5-mini");
    assert_eq!(rt.status.model, "session-model");
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("model = \"gpt-5-mini\""));
}

#[test]
fn settings_startup_model_toasts_duplicate_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "api_key = \"test-key\"\nmodel = \"gpt-5\"\n\n[[models]]\nid = \"gpt-5\"\n\n[[models]]\nid = \"gpt-5\"\n",
    )
    .unwrap();
    let mut rt = runtime_at(path.as_path());
    let mut view = RecordingView::new();
    view.hosted = true;
    show_settings(&mut rt, &mut view);
    let texts = view.toasts.lock().expect("toasts");
    assert!(
        texts
            .iter()
            .any(|text| text == "duplicate model id: default/gpt-5. Give each model a unique id within its provider."),
        "{texts:?}"
    );
}

#[tokio::test]
async fn settings_threshold_updates_header_and_next_check() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "auto_compact_threshold_percent = 73\n").unwrap();
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.config_path = Some(path.clone());
    rt.status.auto_compact_threshold_percent = 73;
    let mut view = RecordingView::new();
    apply_setting_cycle(&mut rt, SettingId::Threshold, &mut view);
    assert_eq!(rt.status.auto_compact_threshold_percent, 80);
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("auto_compact_threshold_percent = 80"));
    assert!(matches!(
        cmd_rx.recv().await,
        Some(SessionCommand::SetAutoCompactThreshold { percent: 80 })
    ));
}

#[test]
fn settings_write_failure_keeps_follow_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "follow_up_behavior = [\n").unwrap();
    let mut rt = runtime_at(path.as_path());
    let mut view = RecordingView::new();
    view.hosted = true;
    apply_setting_cycle(&mut rt, SettingId::FollowUp, &mut view);
    assert_eq!(rt.follow_up, FollowUpBehavior::Steer);
    let kinds = view.toast_kinds.lock().expect("kinds");
    let texts = view.toasts.lock().expect("toasts");
    assert!(texts.iter().any(|text| text.starts_with("config.toml:")));
    assert!(kinds.contains(&ToastKind::Danger));
}

#[test]
fn settings_catalog_error_inserts_new_model_so_cycle_advances() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "api_key = \"test-key\"\nmodel = \"custom\"\n\n[[models]]\nid = \"gpt-5\"\n\n[[models]]\nid = \"gpt-5-mini\"\n\n[[models]]\nid = \"\"\n",
    )
    .unwrap();
    let mut rt = runtime_at(path.as_path());
    let mut view = RecordingView::new();
    show_settings(&mut rt, &mut view);
    assert_eq!(rt.startup_model.label(), "custom");
    assert_eq!(startup_labels(&rt), ["custom", "gpt-5", "gpt-5-mini"]);
    apply_setting_cycle(&mut rt, SettingId::StartupModel, &mut view);
    assert_eq!(rt.startup_model.label(), "gpt-5");
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("model = \"gpt-5\""));
}

#[test]
fn settings_startup_rejects_a_document_that_only_the_catalog_can_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let config =
        "api_key = \"test-key\"\nmodel = \"custom\"\nmodels = [{ id = \"gpt-5\" }, { id = 1 }]\n";
    std::fs::write(&path, config).unwrap();
    let mut rt = runtime_at(&path);
    let mut view = RecordingView::new();
    show_settings(&mut rt, &mut view);
    assert_eq!(startup_labels(&rt), ["custom", "gpt-5"]);
    apply_setting_cycle(&mut rt, SettingId::StartupModel, &mut view);
    assert_eq!(rt.startup_model.label(), "custom");
    assert_eq!(std::fs::read_to_string(path).unwrap(), config);
}

fn user_image_paths(items: &[ConversationItem]) -> Vec<Vec<String>> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(user) => Some(
                user.images
                    .iter()
                    .map(|image| match image {
                        protocol::ImageRef::Path { path } => path.clone(),
                        protocol::ImageRef::Url { url } => url.clone(),
                    })
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

async fn wait_user_images(handle: &SessionHandle) -> Vec<Vec<String>> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let items = handle.items().await.unwrap_or_default();
        let images = user_image_paths(&items);
        if images.iter().any(|row| !row.is_empty()) {
            return images;
        }
        if std::time::Instant::now() >= deadline {
            panic!("timed out waiting for user images: {items:?}");
        }
        sleep(Duration::from_millis(20)).await;
    }
}

async fn spawn_image_session(
    dir: &std::path::Path,
    scripts: Vec<ScriptedResponse>,
) -> SessionHandle {
    let cwd = dir.to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    )
}

fn runtime_with_handle(handle: SessionHandle) -> SessionRuntime {
    let mut rt = test_runtime();
    rt.handle = handle;
    rt
}

fn unprompted_terminal_event(event: crossterm::event::Event) -> CapturedTerminalEvent {
    TerminalEventCapture::default().capture(event, None)
}

fn enter_key() -> crossterm::event::Event {
    crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::NONE,
    ))
}

fn ctrl_enter_key() -> crossterm::event::Event {
    crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::CONTROL,
    ))
}

#[tokio::test]
async fn session_ui_chip_only_prompt_attaches_user_images() {
    let dir = tempfile::tempdir().unwrap();
    let handle = spawn_image_session(dir.path(), vec![completed_text("ok")]).await;
    let mut rt = runtime_with_handle(handle);
    let mut view = crate::tui::TuiView::headless_for_test(80, 24);
    assert!(view
        .input
        .insert_image(protocol::ImageRef::path("/tmp/a.png")));
    let event = view.handle_crossterm(enter_key()).expect("chip submit");
    rt.dispatch_input(event, &mut view).await;
    let images = wait_user_images(&rt.handle).await;
    assert_eq!(images, vec![vec!["/tmp/a.png".to_string()]]);
}

#[tokio::test]
async fn queue_submit_preserves_image_only_input_mid_turn() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.running_key = Some(TurnKey {
        prompt_id: "running".into(),
        generation: 7,
    });
    rt.queue.running_prompt_id = Some("running".into());
    let mut view = crate::tui::TuiView::headless_for_test(80, 24);
    assert!(view
        .input
        .insert_image(protocol::ImageRef::path("/tmp/shot.png")));
    rt.dispatch_input(InputEvent::QueueSubmit, &mut view).await;
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Prompt {
            route: FollowUpRoute::Queue,
            image_spans,
            ..
        }) if image_spans.len() == 1
    ));
}

#[tokio::test]
async fn session_ui_chip_steer_attaches_user_images() {
    let dir = tempfile::tempdir().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let handle = spawn_image_session(
        dir.path(),
        vec![
            ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("ok", vec![]),
                }],
            },
            completed_text("after"),
        ],
    )
    .await;
    let mut events = handle.subscribe().unwrap();
    let mut rt = runtime_with_handle(handle);
    let mut view = crate::tui::TuiView::headless_for_test(80, 24);
    rt.dispatch_input(InputEvent::Line("hold".into()), &mut view)
        .await;
    let key = timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Some(SessionEvent::PromptQueueState {
                    running_key: Some(key),
                    ..
                }) => return key,
                Some(_) => {}
                None => panic!("event channel closed"),
            }
        }
    })
    .await
    .expect("running key");
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("sampler started");
    rt.running_key = Some(key);
    assert!(view
        .input
        .insert_image(protocol::ImageRef::path("/tmp/shot.png")));
    let event = view.handle_crossterm(ctrl_enter_key()).expect("steer");
    assert!(matches!(event, InputEvent::SteerSubmit));
    rt.dispatch_input(event, &mut view).await;
    release.notify_one();
    let images = wait_user_images(&rt.handle).await;
    assert!(
        images
            .iter()
            .any(|row| row == &vec!["/tmp/shot.png".to_string()]),
        "{images:?}"
    );
}

#[tokio::test]
async fn session_ui_chip_skill_attaches_user_images() {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join(".tandrio/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "Review the diff.\n").unwrap();
    let handle = spawn_image_session(dir.path(), vec![completed_text("ok")]).await;
    let mut rt = runtime_with_handle(handle);
    rt.skills_cache = rt.handle.skills_status();
    assert!(
        rt.skills_cache.iter().any(|skill| skill.name == "review"),
        "review skill must be discovered: {:?}",
        rt.skills_cache
            .iter()
            .map(|skill| skill.name.clone())
            .collect::<Vec<_>>()
    );
    let mut view = crate::tui::TuiView::headless_for_test(80, 24);
    view.input.insert_str("/skills review ");
    assert!(view
        .input
        .insert_image(protocol::ImageRef::path("/tmp/a.png")));
    let event = view.handle_crossterm(enter_key()).expect("skill submit");
    rt.dispatch_input(event, &mut view).await;
    let images = wait_user_images(&rt.handle).await;
    assert_eq!(images, vec![vec!["/tmp/a.png".to_string()]]);
}

#[tokio::test]
async fn session_ui_chip_compact_is_a_prompt() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    let text = "/compact [Image: a.png]";
    let placeholder = "[Image: a.png]";
    let start = text.find(placeholder).unwrap();
    let mut view = RecordingView::new();
    rt.dispatch_input(
        InputEvent::ComposerSubmit(crate::ui::Submission {
            text: text.into(),
            image_spans: vec![protocol::ImageSpan {
                id: "img-1".into(),
                start,
                end: start + placeholder.len(),
                placeholder: placeholder.into(),
                image: protocol::ImageRef::path("/tmp/a.png"),
            }],
            command_text: "/compact".into(),
        }),
        &mut view,
    )
    .await;
    match cmd_rx.try_recv() {
        Ok(SessionCommand::Prompt {
            text: got,
            image_spans,
            ..
        }) => {
            assert_eq!(got, text);
            assert_eq!(image_spans.len(), 1);
            assert!(matches!(
                &image_spans[0].image,
                protocol::ImageRef::Path { path } if path == "/tmp/a.png"
            ));
        }
        Ok(SessionCommand::Compact { .. }) => panic!("compact must not run with an image chip"),
        Ok(_) => panic!("expected Prompt, not another command"),
        Err(_) => panic!("expected Prompt"),
    }
}

#[test]
fn settings_timestamps_cycle_writes_off_then_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = \"gpt-5\"\n").unwrap();
    let mut rt = runtime_at(path.as_path());
    let mut view = RecordingView::new();
    apply_setting_cycle(&mut rt, SettingId::Timestamps, &mut view);
    assert_eq!(rt.show_timestamps, ShowTimestamps::Off);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("show_timestamps = \"off\""), "{text}");
    apply_setting_cycle(&mut rt, SettingId::Timestamps, &mut view);
    assert_eq!(rt.show_timestamps, ShowTimestamps::On);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("show_timestamps = \"on\""), "{text}");
    assert!(text.contains("model = \"gpt-5\""), "{text}");
}

#[test]
fn settings_missing_config_path_keeps_persisted_rows() {
    let mut rt = test_runtime();
    assert!(rt.config_path.is_none());
    let mut view = RecordingView::new();
    view.hosted = true;
    apply_setting_cycle(&mut rt, SettingId::Permission, &mut view);
    assert!(rt.permission.accept_edits() && !rt.permission.bypass());
    apply_setting_cycle(&mut rt, SettingId::FollowUp, &mut view);
    apply_setting_cycle(&mut rt, SettingId::Threshold, &mut view);
    apply_setting_cycle(&mut rt, SettingId::RunEdit, &mut view);
    apply_setting_cycle(&mut rt, SettingId::Timestamps, &mut view);
    apply_setting_cycle(&mut rt, SettingId::Theme, &mut view);
    apply_setting_cycle(&mut rt, SettingId::StartupModel, &mut view);
    assert_eq!(rt.follow_up, FollowUpBehavior::Steer);
    assert_eq!(rt.status.auto_compact_threshold_percent, 85);
    assert_eq!(rt.live_auto_compact_threshold.load(Ordering::SeqCst), 85);
    assert_eq!(rt.run_edit, RunEditCards::Expanded);
    assert_eq!(rt.show_timestamps, ShowTimestamps::On);
    assert_eq!(rt.theme, ThemePreference::Oscura);
    assert_eq!(rt.startup_model.label(), "gpt-5");
    let texts = view.toasts.lock().expect("toasts");
    assert_eq!(
        texts
            .iter()
            .filter(|text| text.as_str()
                == "config.toml: missing config path. Set TANDRIO_HOME and restart Tandrio.")
            .count(),
        6
    );
}

#[tokio::test]
async fn no_ledger_changes_subscription_stays_pending() {
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "test".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/test.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let mut changes = handle.subscribe_changes();
    let mut other = handle.subscribe_changes();
    let pending = timeout(Duration::from_millis(40), changes.recv()).await;
    assert!(
        pending.is_err(),
        "a session without a ledger must not close the changes subscription"
    );
    assert!(timeout(Duration::from_millis(40), other.recv())
        .await
        .is_err());
}

async fn test_history_snapshot(items: Vec<ConversationItem>) -> chat::HistorySnapshot {
    let dir = tempfile::tempdir().unwrap();
    let chat =
        chat::ChatStateHandle::spawn(dir.path().join("ui-history-fixture.jsonl"), "sys".into())
            .await
            .unwrap();
    chat.replace_items(items).await.unwrap();
    let snapshot = chat.items().await.unwrap();
    chat.shutdown_history().await.unwrap();
    snapshot
}

#[cfg(unix)]
#[tokio::test]
async fn clear_releases_the_old_history_while_the_original_handle_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let (_, path) = chat::create_session_file(dir.path()).unwrap();
    let original = AgentHost::new_session(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(path.clone()),
        test_wiring(),
    )
    .await
    .unwrap();

    let (_replacement, _events) = handle_clear(&original, false, || async { Ok(dummy_handle()) })
        .await
        .unwrap();
    assert!(chat::SessionWriteLease::acquire(&path).is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn uninstalled_candidate_releases_history_after_preparation_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (_, path) = chat::create_session_file(dir.path()).unwrap();
    let candidate = AgentHost::new_session(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(path.clone()),
        test_wiring(),
    )
    .await
    .unwrap();
    let _retained_history = candidate.fork_handle().unwrap();
    let mut events = candidate.subscribe().unwrap();

    assert!(
        matches!(PreparedSession::from_handle(candidate).await, Err(err) if err.contains("AlreadySubscribed"))
    );
    timeout(Duration::from_secs(2), async {
        while events.recv().await.is_some() {}
        while chat::SessionWriteLease::acquire(&path).is_err() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("discarded candidate must release its history even with another reference");
}

#[cfg(unix)]
#[tokio::test]
async fn uninstalled_candidate_retries_after_its_first_shutdown_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed_listed_history(dir.path(), "candidate").await;
    let candidate = AgentHost::new_session(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(path.clone()),
        test_wiring(),
    )
    .await
    .unwrap();
    let _retained_history = candidate.fork_handle().unwrap();
    let clear_failure = candidate.shutdown_test_hold_clearer();
    let release = Arc::new(Notify::new());
    release.notify_one();
    candidate.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
        started: Arc::new(Notify::new()),
        release,
        fail_with: Some("injected candidate shutdown failure".into()),
    }));
    let _events = candidate.subscribe().unwrap();

    assert!(
        matches!(PreparedSession::from_handle(candidate).await, Err(err) if err.contains("AlreadySubscribed"))
    );
    assert!(matches!(
        chat::SessionWriteLease::acquire(&path),
        Err(chat::ChatError::WriterActive)
    ));
    clear_failure();
    timeout(Duration::from_secs(3), async {
        while chat::SessionWriteLease::acquire(&path).is_err() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the discarded candidate should release its writer once its shutdown can be retried");
}

#[cfg(unix)]
#[tokio::test]
async fn resume_switch_releases_outgoing_history_after_shutdown_failure_or_timeout() {
    for timed_out in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path_a = seed_listed_history(dir.path(), "from A").await;
        let path_b = seed_listed_history(dir.path(), "from B").await;
        let id_a = chat::session_file_id(&path_a).unwrap();
        let id_b = chat::session_file_id(&path_b).unwrap();
        let (permission, asks_rx) = InteractivePermission::pair();
        let wiring = test_wiring().with_subagents(false);
        let factory = live_host_factory(
            dir.path().to_path_buf(),
            permission.clone(),
            Arc::new(AtomicUsize::new(0)),
        );
        let handle = AgentHost::new_session(
            dir.path().to_path_buf(),
            test_sampler_config(),
            permission.clone(),
            Some(path_a.clone()),
            wiring.clone(),
        )
        .await
        .unwrap();
        if timed_out {
            handle.set_receipt_timeout_for_test(Duration::from_millis(80));
        }
        let _retained_history = handle.fork_handle().unwrap();
        let clear_failure = handle.shutdown_test_hold_clearer();
        let release = Arc::new(Notify::new());
        if !timed_out {
            release.notify_one();
        }
        handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
            started: Arc::new(Notify::new()),
            release: release.clone(),
            fail_with: (!timed_out).then(|| "injected outgoing shutdown failure".into()),
        }));
        let events = handle.subscribe().unwrap();
        let (input_tx, input_rx) = input_event_channel();
        let mut view = RecordingView::new();
        let bound = view.bound_changes.clone();
        let ui = tokio::spawn(async move {
            run_session_loop_with_factory(
                handle,
                events,
                permission,
                asks_rx,
                input_rx,
                None,
                None,
                test_sampler_config(),
                wiring,
                factory,
                &mut view,
            )
            .await
        });

        input_tx.send(InputEvent::ResumeSession(path_b)).unwrap();
        timeout(Duration::from_secs(3), async {
            while bound.lock().unwrap().last() != Some(&id_b) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("replacement should finish its bounded wait and install B");
        assert!(matches!(
            chat::SessionWriteLease::acquire(&path_a),
            Err(chat::ChatError::WriterActive)
        ));
        if timed_out {
            release.notify_one();
        } else {
            clear_failure();
        }
        timeout(Duration::from_secs(3), async {
            while chat::SessionWriteLease::acquire(&path_a).is_err() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("A should release its writer after shutdown completes");
        input_tx.send(InputEvent::ResumeSession(path_a)).unwrap();
        timeout(Duration::from_secs(3), async {
            while bound.lock().unwrap().last() != Some(&id_a) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the same UI must be able to resume A again");
        input_tx.send(InputEvent::Line("/exit".into())).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(3), ui).await.unwrap().unwrap(),
            0
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ordinary_exit_releases_history_after_shutdown_failure_or_timeout() {
    for timed_out in [false, true] {
        for exit_mode in ["command", "eof", "channel_closed"] {
            let dir = tempfile::tempdir().unwrap();
            let path = seed_listed_history(dir.path(), "history to resume later").await;
            let (permission, asks_rx) = InteractivePermission::pair();
            let wiring = test_wiring()
                .with_active_route(test_active_route())
                .with_child_config_resolver(Arc::new(NoopChildConfigResolver));
            let handle = AgentHost::new_session(
                dir.path().to_path_buf(),
                test_sampler_config(),
                permission.clone(),
                Some(path.clone()),
                wiring.clone(),
            )
            .await
            .unwrap();
            handle.set_receipt_timeout_for_test(Duration::from_millis(80));
            let _retained_history = handle.fork_handle().unwrap();
            let clear_failure = handle.shutdown_test_hold_clearer();
            let release = Arc::new(Notify::new());
            if !timed_out {
                release.notify_one();
            }
            handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
                started: Arc::new(Notify::new()),
                release: release.clone(),
                fail_with: (!timed_out).then(|| "injected ordinary exit shutdown failure".into()),
            }));
            let events = handle.subscribe().unwrap();
            let (input_tx, input_rx) = input_event_channel();
            match exit_mode {
                "command" => input_tx.send(InputEvent::Line("/exit".into())).unwrap(),
                "eof" => input_tx.send(InputEvent::Eof).unwrap(),
                _ => drop(input_tx),
            }
            let mut view = RecordingView::new();
            let code = timeout(
                Duration::from_secs(2),
                run_session_loop_with_factory(
                    handle,
                    events,
                    permission,
                    asks_rx,
                    input_rx,
                    None,
                    None,
                    test_sampler_config(),
                    wiring,
                    hanging_factory(Arc::new(AtomicUsize::new(0))),
                    &mut view,
                ),
            )
            .await
            .expect("exit should return within its cleanup deadline");
            assert_eq!(code, 0);
            assert!(!view.exit_warnings.lock().unwrap().is_empty());
            assert!(matches!(
                chat::SessionWriteLease::acquire(&path),
                Err(chat::ChatError::WriterActive)
            ));
            if timed_out {
                release.notify_one();
            } else {
                clear_failure();
            }
            timeout(Duration::from_secs(3), async {
                while chat::SessionWriteLease::acquire(&path).is_err() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!("{exit_mode} must continue history cleanup after returning")
            });
        }
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retirement_retries_child_cleanup_after_the_root_has_closed() {
    let dir = tempfile::tempdir().unwrap();
    let child_capture = Arc::new(Mutex::new(None));
    let release = Arc::new(Notify::new());
    release.notify_one();
    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: dir.path().to_path_buf(),
        })
        .with_active_route(test_active_route())
        .with_file_op_lock(tools::FileOpLock::new())
        .with_child_config_resolver(Arc::new(NoopChildConfigResolver))
        .with_sampler_override(scripted_handle(vec![completed_text("ok")]).0)
        .with_child_sampler_factory(|_| scripted_handle(vec![ScriptedResponse::HangUntilCancel]).0)
        .with_child_observer({
            let child_capture = child_capture.clone();
            move |child| {
                child.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
                    started: Arc::new(Notify::new()),
                    release: release.clone(),
                    fail_with: Some("injected child shutdown failure".into()),
                }));
                *child_capture.lock().unwrap() =
                    Some((child.session_path(), child.shutdown_test_hold_clearer()));
            }
        });
    let handle = AgentHost::new_session(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::deny_by_default()),
        None,
        wiring,
    )
    .await
    .unwrap();
    handle.begin_idle_checkpoint_for_test(1);
    let control = handle.agent_control().unwrap();
    control
        .spawn_agent(
            "worker",
            "stay running".into(),
            None,
            Some(tools::ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-worker",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    let (child_path, clear_failure) = child_capture.lock().unwrap().take().unwrap();

    let report = handle.retire().await.unwrap();
    assert!(handle.is_root_shutdown_confirmed());
    assert!(report
        .unconfirmed_agent_paths
        .iter()
        .any(|path| path == "/root/worker"));
    assert!(matches!(
        chat::SessionWriteLease::acquire(&child_path),
        Err(chat::ChatError::WriterActive)
    ));
    clear_failure();
    timeout(Duration::from_secs(3), async {
        while chat::SessionWriteLease::acquire(&child_path).is_err() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("retirement must keep retrying the unconfirmed child");
    timeout(Duration::from_secs(3), async {
        while !handle.retire().await.unwrap().is_clean() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("retirement must publish the confirmed tree cleanup");
    assert!(chat::SessionWriteLease::acquire(&handle.session_path()).is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn exit_retains_the_writer_until_a_root_without_subagents_confirms_shutdown() {
    for has_history in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (_, path) = chat::create_session_file(dir.path()).unwrap();
        let handle = AgentHost::new_session(
            dir.path().to_path_buf(),
            test_sampler_config(),
            Arc::new(AtomicPermission::deny_by_default()),
            Some(path.clone()),
            test_wiring().with_subagents(false),
        )
        .await
        .unwrap();
        if has_history {
            handle
                .push_item(ConversationItem::user("keep this history"))
                .await
                .unwrap();
        }
        let release = Arc::new(Notify::new());
        release.notify_one();
        handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
            started: Arc::new(Notify::new()),
            release,
            fail_with: Some("injected shutdown failure".into()),
        }));

        let warnings = crate::session_ui::handle_exit_with_warnings(&handle, false).await;
        assert!(warnings
            .iter()
            .any(|text| text.contains("injected shutdown failure")));
        assert!(matches!(
            chat::SessionWriteLease::acquire(&path),
            Err(chat::ChatError::WriterActive)
        ));
        handle.set_shutdown_test_hold(None);
        timeout(Duration::from_secs(3), async {
            while chat::SessionWriteLease::acquire(&path).is_err() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("exit should continue retrying cleanup after the failure clears");
        timeout(Duration::from_secs(3), async {
            while !crate::session_ui::handle_exit_with_warnings(&handle, false)
                .await
                .is_empty()
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("retirement watch should settle with no warnings once shutdown completes");
        assert!(chat::SessionWriteLease::acquire(&path).is_ok());
    }
}

#[tokio::test]
async fn session_replacement_and_clear_await_outgoing_shutdown_before_installing_next_session() {
    // 1. handle_clear awaits ConfirmShutdownWithReport
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let old_handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "old-clear".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/old-clear.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let clear_task = tokio::spawn(async move {
        handle_clear(&old_handle, false, || async { Ok(dummy_handle()) }).await
    });

    let mut saw_confirm_shutdown = false;
    let mut respond_to_clear = None;
    for _ in 0..10 {
        if let Ok(Some(SessionCommand::ConfirmShutdownWithReport { respond_to })) =
            timeout(Duration::from_millis(100), cmd_rx.recv()).await
        {
            saw_confirm_shutdown = true;
            respond_to_clear = Some(respond_to);
            break;
        }
    }
    assert!(
        saw_confirm_shutdown,
        "handle_clear must send ConfirmShutdownWithReport to outgoing session"
    );
    sleep(Duration::from_millis(50)).await;
    assert!(
        !clear_task.is_finished(),
        "handle_clear must await outgoing session shutdown before completing"
    );
    let _ = respond_to_clear
        .unwrap()
        .send(Ok(tools::ShutdownCleanupReport {
            cleanup_unconfirmed_task_ids: vec!["orphan-clear-task".into()],
            timed_out: false,
        }));
    let res = timeout(Duration::from_secs(2), clear_task)
        .await
        .expect("clear_task within timeout")
        .expect("clear task join");
    assert!(res.is_ok(), "handle_clear succeeded");

    // 2. install_prepared_session awaits ConfirmShutdownWithReport
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let mut old_handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "old-replace".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/old-replace.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let (new_cmd_tx, new_cmd_rx) = mpsc::unbounded_channel();
    drop(new_cmd_rx);
    let (_new_event_tx, new_event_rx) = session_event_channel();
    let new_handle = SessionHandle::from_parts(
        new_cmd_tx,
        new_event_rx,
        "new-session".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/new-session.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let (_dummy_tx, dummy_rx) = session_event_channel();
    let prepared = PreparedSession {
        guard: crate::session_ui::UninstalledHandleGuard::capture(new_handle),
        events: dummy_rx,
        items: chat::HistorySnapshot::default(),
        worktree_root: None,
        worktree_warnings: Vec::new(),
    };

    let mut view = RecordingView::new();
    let (_asks_tx, mut asks_rx) = mpsc::unbounded_channel();
    let mut queue = PromptQueueView::default();
    let mut active_ask = None;
    let mut cancel_ack = None;
    let mut compact_rx = None;
    let mut rewind_rx = None;
    let mut mcp_rx = None;
    let mut mcp_cache = Vec::new();
    let mut skills_rx = None;
    let mut skill_toggle_rx = None;
    let mut skills_cache = Vec::new();
    let mut reload_rx = None;
    let mut delete_rx = None;
    let mut route_receipt = None;
    let mut route_input_queue = std::collections::VecDeque::new();
    let mut replaying_route_inputs = true;
    let mut route_input_replay_cancelled = true;
    route_input_queue.push_back(InputEvent::Line("stale old-session input".into()));
    let mut pending_line = None;
    let mut pending_rewind = None;
    let mut after_cancel = AfterCancel::None;
    let (_event_tx2, mut events) = session_event_channel();

    let install_task = tokio::spawn(async move {
        crate::session_ui::install_prepared_session(
            &mut old_handle,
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
            &mut reload_rx,
            &mut delete_rx,
            &mut route_receipt,
            &mut route_input_queue,
            &mut replaying_route_inputs,
            &mut route_input_replay_cancelled,
            &mut pending_line,
            &mut pending_rewind,
            &mut after_cancel,
            &mut view,
            prepared,
            None,
        )
        .await;
        (
            old_handle,
            view,
            route_input_queue,
            replaying_route_inputs,
            route_input_replay_cancelled,
        )
    });

    let mut saw_confirm_shutdown = false;
    let mut respond_to_replace = None;
    for _ in 0..10 {
        if let Ok(Some(SessionCommand::ConfirmShutdownWithReport { respond_to })) =
            timeout(Duration::from_millis(100), cmd_rx.recv()).await
        {
            saw_confirm_shutdown = true;
            respond_to_replace = Some(respond_to);
            break;
        }
    }
    assert!(
        saw_confirm_shutdown,
        "install_prepared_session must send ConfirmShutdownWithReport to outgoing session"
    );
    sleep(Duration::from_millis(50)).await;
    assert!(
        !install_task.is_finished(),
        "install_prepared_session must await outgoing session shutdown"
    );
    let _ = respond_to_replace
        .unwrap()
        .send(Ok(tools::ShutdownCleanupReport {
            cleanup_unconfirmed_task_ids: vec!["orphan-replace-task".into()],
            timed_out: false,
        }));
    let (
        final_handle,
        final_view,
        route_input_queue,
        replaying_route_inputs,
        route_input_replay_cancelled,
    ) = timeout(Duration::from_secs(2), install_task)
        .await
        .expect("install_task within timeout")
        .expect("join install_task");
    assert_eq!(final_handle.session_id(), "new-session");
    assert!(route_input_queue.is_empty());
    assert!(!replaying_route_inputs);
    assert!(!route_input_replay_cancelled);
    let systems = final_view.systems.lock().unwrap();
    assert!(
        systems.iter().any(|s| s.contains("orphan-replace-task")),
        "view must receive warning about orphan-replace-task, got {systems:?}"
    );
}

#[tokio::test]
async fn tui_emits_single_task_completion_line_per_task_across_replay_and_does_not_echo_fake_user_on_wake(
) {
    let mut rt = test_runtime();
    let mut view = RecordingView::new();

    let event = SessionEvent::TaskCompleted {
        session_id: "test".into(),
        task_id: "bg-task-1".into(),
        tool_call_id: None,
        label: "build".into(),
        duration_ms: 120,
        termination: tools::TerminationReason::Exited(0),
        output_drain_incomplete: false,
        cleanup_unconfirmed: false,
        log_availability: tools::LogAvailability::Available,
        summary: "build: Exited(0)".into(),
        correlation: None,
    };

    rt.apply_task_event(&event, &mut view);
    let count1 = view.systems.lock().unwrap().len();
    assert_eq!(count1, 1, "first TaskCompleted must emit one system line");

    rt.apply_task_event(&event, &mut view);
    let count2 = view.systems.lock().unwrap().len();
    assert_eq!(
        count2, 1,
        "duplicate TaskCompleted must be deduplicated by reported_completed_tasks"
    );

    let mut hosted = RecordingView::new();
    hosted.hosted = true;
    let mut interactive = test_runtime();
    interactive.apply_task_event(&event, &mut hosted);
    interactive.apply_task_event(&event, &mut hosted);
    assert_eq!(
        interactive.task_completions.as_ref().unwrap().message(),
        "Task completed · build"
    );
    let mut another = event.clone();
    if let SessionEvent::TaskCompleted { task_id, .. } = &mut another {
        *task_id = "second".into();
    }
    interactive.apply_task_event(&another, &mut hosted);
    assert_eq!(
        interactive.task_completions.take().unwrap().message(),
        "2 tasks completed · /tasks"
    );
    assert!(hosted.systems.lock().unwrap().is_empty());
    if let SessionEvent::TaskCompleted {
        task_id,
        termination,
        ..
    } = &mut another
    {
        *task_id = "failure".into();
        *termination = tools::TerminationReason::Exited(1);
    }
    interactive.apply_task_event(&another, &mut hosted);
    assert!(hosted.systems.lock().unwrap()[0].contains("failed (exit 1)"));

    let mut text_view = RecordingView::new();
    let mut text_runtime = test_runtime();
    text_runtime.apply_task_event(&another, &mut text_view);
    text_runtime.apply_task_event(&another, &mut text_view);
    assert_eq!(
        text_view.systems.lock().unwrap().as_slice(),
        ["background task failure (build): failed (exit 1)"]
    );
    assert!(text_view.toasts.lock().unwrap().is_empty());

    let restored_item =
        ConversationItem::BackgroundTaskNotice(protocol::BackgroundTaskNoticeItem {
            notice_seq: 1,
            delivery_id: "del-1".into(),
            remaining_pending: 0,
            summary: "bg-task-restored completed".into(),
            entries: vec![protocol::BackgroundTaskNoticeEntry {
                task_id: "bg-task-restored".into(),
                label: "test".into(),
                status: protocol::BackgroundTaskNoticeStatus::Completed,
                exit_code: Some(0),
                signal: None,
                duration_ms: Some(50),
                output_note: None,
                cleanup_unconfirmed: false,
            }],
        });
    rt.seed_completed_tasks(std::slice::from_ref(&restored_item));
    assert!(rt.reported_completed_tasks.contains("bg-task-restored"));

    let event_restored = SessionEvent::TaskCompleted {
        session_id: "test".into(),
        task_id: "bg-task-restored".into(),
        tool_call_id: None,
        label: "test".into(),
        duration_ms: 50,
        termination: tools::TerminationReason::Exited(0),
        output_drain_incomplete: false,
        cleanup_unconfirmed: false,
        log_availability: tools::LogAvailability::Available,
        summary: "test: Exited(0)".into(),
        correlation: None,
    };
    rt.apply_task_event(&event_restored, &mut view);
    assert_eq!(
        view.systems.lock().unwrap().len(),
        1,
        "restored task must not emit completion line again"
    );

    let mut transcript = crate::tui::TranscriptModel::default();
    transcript.replace_items(&[restored_item]);
    let entries = transcript.entries();
    assert_eq!(entries.len(), 1);
    assert!(
        matches!(
            entries[0],
            crate::tui::TranscriptEntry::BackgroundTaskNotice { .. }
        ),
        "restored BackgroundTaskNotice must become TranscriptEntry::BackgroundTaskNotice"
    );
    assert!(
        !matches!(entries[0], crate::tui::TranscriptEntry::User { .. }),
        "BackgroundTaskNotice must never be TranscriptEntry::User"
    );

    let wake_event = SessionEvent::BackgroundWakeStarted {
        turn_id: "wake-turn-1".into(),
        task_ids: vec!["bg-task-1".into()],
    };
    rt.apply_prompt_lifecycle(&wake_event, &mut view);
    assert_eq!(
        view.turn_begun.load(Ordering::SeqCst),
        1,
        "wake must begin turn"
    );
    assert!(
        view.users.lock().unwrap().is_empty(),
        "wake must NOT call echo_user"
    );
}

#[tokio::test]
async fn tasks_panel_reflects_session_isolation_only_showing_active_session_tasks() {
    let mut rt = test_runtime();
    let mut view = RecordingView::new();

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let active_session_id = "session-active";
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        active_session_id.into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/dummy.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    rt.handle = handle;

    let active_task = tools::TaskRecordSnapshot {
        provenance: None,
        origin: tools::TaskOrigin::Background,
        detached: false,
        id: "task-active-1".into(),
        tool_call_id: None,
        owner_session_id: Some(active_session_id.into()),
        owner_agent_path: None,
        command: "cargo build".into(),
        description: Some("Build active".into()),
        cwd: None,
        started_at_ms: 1000,
        finished_at_ms: None,
        phase: tools::TaskPhase::Running,
        termination: None,
        cleanup_unconfirmed: false,
        output_drain_incomplete: false,
        log_availability: tools::LogAvailability::Available,
        output_bytes: 100,
        tail_preview: String::new(),
        delivery: None,
        needs_model_delivery: false,
        origin_branch_active: true,
    };
    let active_task_clone = active_task.clone();
    let killed_tasks = Arc::new(Mutex::new(Vec::new()));
    let killed_clone = killed_tasks.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(vec![active_task_clone.clone()]));
                }
                SessionCommand::KillSessionTask {
                    task_id,
                    respond_to,
                } => {
                    killed_clone.lock().unwrap().push(task_id.clone());
                    if task_id == "task-active-1" {
                        let _ = respond_to.send(Ok(tools::KillOutcome::Killed));
                    } else {
                        let _ = respond_to
                            .send(Err(format!("task {task_id} not found in active session")));
                    }
                }
                _ => {}
            }
        }
    });

    // 1. Verify dispatching InputEvent::OpenTasks lists tasks from active session handle
    let res = rt.dispatch_input(InputEvent::OpenTasks, &mut view).await;
    assert_eq!(res, None);

    // Verify view received OverlayCommand::Open(OverlayOpen::Tasks { .. })
    {
        let opens = view.tasks_overlays.lock().unwrap();
        assert_eq!(opens.len(), 1, "OpenTasks must open tasks overlay");
        assert_eq!(opens[0].len(), 1);
        assert_eq!(opens[0][0].id, "task-active-1");
        assert_eq!(
            opens[0][0].owner_session_id.as_deref(),
            Some(active_session_id)
        );
        assert!(opens[0].iter().all(|t| t.id != "subagent-task"));
    }
    assert!(view.overlay_open(OverlayKind::Tasks));

    // 2. Verify subagent tasks are isolated: only tasks for the active session are listed
    let tasks = rt.handle.list_tasks().await.unwrap_or_default();
    assert_eq!(tasks.len(), 1);
    for t in &tasks {
        if let Some(owner) = &t.owner_session_id {
            assert_eq!(
                owner,
                &rt.handle.session_id(),
                "tasks must only belong to active session"
            );
        }
    }

    // 3. Verify kill task from ui only targets active session tasks
    let kill_res = rt
        .dispatch_input(
            InputEvent::TasksKill {
                owner_session_id: None,
                task_id: "subagent-task".into(),
            },
            &mut view,
        )
        .await;
    assert_eq!(kill_res, None);
    assert!(killed_tasks
        .lock()
        .unwrap()
        .contains(&"subagent-task".to_string()));
    assert!(view
        .systems
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.contains("kill task error")));

    let kill_active = rt
        .dispatch_input(
            InputEvent::TasksKill {
                owner_session_id: None,
                task_id: "task-active-1".into(),
            },
            &mut view,
        )
        .await;
    assert_eq!(kill_active, None);
    assert!(killed_tasks
        .lock()
        .unwrap()
        .contains(&"task-active-1".to_string()));

    // 4. Verify live overlay refresh on TaskStarted / TaskCompleted when panel is open
    let start_event = SessionEvent::TaskStarted {
        origin: tools::TaskOrigin::Background,
        detached: false,
        session_id: rt.handle.session_id(),
        task_id: "task-active-1".into(),
        command: "cargo build".into(),
        description: None,
        tool_call_id: None,
        cwd: None,
        started_at_ms: 1000,
        correlation: None,
    };
    rt.apply_task_lifecycle_event(&start_event, &mut view).await;
    let count_refreshes = view.tasks_overlays.lock().unwrap().len();
    assert!(
        count_refreshes >= 2,
        "TaskStarted while Tasks panel is open must trigger live refresh"
    );

    // Close tasks overlay
    let _ = view.overlay(OverlayCommand::Close(OverlayKind::Tasks));
    assert!(!view.overlay_open(OverlayKind::Tasks));

    // When panel is closed, TaskStarted does NOT trigger overlay refresh
    rt.apply_task_lifecycle_event(&start_event, &mut view).await;
    assert_eq!(
        view.tasks_overlays.lock().unwrap().len(),
        count_refreshes,
        "TaskStarted while panel closed must not refresh overlay"
    );
}

#[tokio::test]
async fn cursor_left_leaves_a_live_foreground_command_running() {
    let dir = tempfile::tempdir().unwrap();
    let call = tool_call(
        "foreground",
        "bash",
        r#"{"command":"echo ready; while [ ! -f release ]; do sleep 0.02; done; touch finished"}"#,
    );
    let handle = spawn_image_session(
        dir.path(),
        vec![completed_with_calls("", vec![call]), completed_text("done")],
    )
    .await;
    let mut events = handle.subscribe().unwrap();
    let mut view = TuiView::headless_for_test(100, 24);
    view.begin_turn();
    let _turn = handle.submit_prompt("run the command".into()).unwrap();
    timeout(Duration::from_secs(10), async {
        let mut pressed = false;
        while let Some(event) = events.recv().await {
            view.apply_event(&event);
            match event {
                SessionEvent::ToolOutputDelta { text, .. }
                | SessionEvent::ToolOutputBytes { text, .. }
                    if !pressed && text.contains("ready") =>
                {
                    for draft in ["", "hello"] {
                        view.input.set_text(draft);
                        let key = crate::tui::test_support::key_mod(
                            KeyCode::Char('b'),
                            KeyModifiers::CONTROL,
                        );
                        assert_eq!(view.handle_crossterm(key), None);
                        assert_eq!(view.input.cursor(), draft.len().saturating_sub(1));
                        assert!(view.toast.is_none());
                    }
                    assert!(handle.list_tasks().await.unwrap().is_empty());
                    pressed = true;
                    std::fs::write(dir.path().join("release"), "").unwrap();
                }
                SessionEvent::TaskStarted { .. } => panic!("unexpected background task"),
                SessionEvent::TurnEnded { outcome, .. } => {
                    assert!(pressed);
                    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
                    assert!(dir.path().join("finished").exists());
                    return;
                }
                _ => {}
            }
        }
        panic!("session closed before the command finished");
    })
    .await
    .expect("foreground command did not finish");
}

#[tokio::test]
async fn tasks_overlay_inspects_and_kills_background_task() {
    let mut rt = test_runtime();
    let mut view = TuiView::headless_for_test(100, 24);

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let active_session_id = "session-tasks";
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        active_session_id.into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/dummy.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    rt.handle = handle;

    let killed = Arc::new(Mutex::new(Vec::new()));
    let killed_clone = killed.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::ListTasks { respond_to } => {
                    let _ = respond_to.send(Ok(vec![tools::TaskRecordSnapshot {
                        provenance: None,
                        origin: tools::TaskOrigin::Background,
                        detached: false,
                        id: "task-ui-1".into(),
                        tool_call_id: Some("call-bg-1".into()),
                        owner_session_id: Some("session-tasks".into()),
                        owner_agent_path: None,
                        command: "sleep 600".into(),
                        description: Some("Slow task".into()),
                        cwd: None,
                        started_at_ms: 1000,
                        finished_at_ms: None,
                        phase: tools::TaskPhase::Running,
                        termination: None,
                        cleanup_unconfirmed: false,
                        output_drain_incomplete: false,
                        log_availability: tools::LogAvailability::Available,
                        output_bytes: 128,
                        tail_preview: "running...".into(),
                        delivery: None,
                        needs_model_delivery: false,
                        origin_branch_active: true,
                    }]));
                }
                SessionCommand::ReadTaskLogPage {
                    task_id,
                    offset,
                    length: _,
                    respond_to,
                } => {
                    let _ = respond_to.send(Ok(tools::TaskLogPage {
                        task_id,
                        offset,
                        next_offset: offset + 128,
                        total_log_bytes: 128,
                        total_stream_bytes: 128,
                        content: "task output live".into(),
                        eof: false,
                        completed: false,
                        log_availability: tools::LogAvailability::Available,
                        integrity_note: None,
                    }));
                }
                SessionCommand::KillSessionTask {
                    task_id,
                    respond_to,
                } => {
                    killed_clone.lock().unwrap().push(task_id);
                    let _ = respond_to.send(Ok(tools::KillOutcome::Killed));
                }
                _ => {}
            }
        }
    });

    // Inspect via /tasks overlay
    let _ = rt.dispatch_input(InputEvent::OpenTasks, &mut view).await;
    assert!(view.overlay_open(OverlayKind::Tasks));

    // Select log page
    let _ = rt
        .dispatch_input(
            InputEvent::TasksSelectPage {
                owner_session_id: None,
                task_id: "task-ui-1".into(),
                offset: 0,
            },
            &mut view,
        )
        .await;

    // Kill task from overlay
    let _ = rt
        .dispatch_input(
            InputEvent::TasksKill {
                owner_session_id: None,
                task_id: "task-ui-1".into(),
            },
            &mut view,
        )
        .await;
    assert!(killed.lock().unwrap().contains(&"task-ui-1".to_string()));
}

#[tokio::test]
async fn command_read_failures_do_not_masquerade_as_empty_results() {
    let mut rt = test_runtime();
    let mut view = RecordingView::new();
    view.hosted = true;
    for (cmd, expected) in [
        ("/copy", "cannot load replies"),
        ("/rewind", "rewind history is unavailable"),
    ] {
        rt.handle_line(cmd.into(), &mut view).await;
        assert!(view
            .toasts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains(expected));
    }
    assert!(rt.pending_rewind.is_none());
    assert!(view.systems.lock().unwrap().is_empty());
}

#[tokio::test]
async fn task_refresh_errors_do_not_interrupt_output_or_repeat() {
    let mut rt = test_runtime();
    let mut view = RecordingView::new();
    view.hosted = true;
    view.tasks_open.store(true, Ordering::SeqCst);
    let event = SessionEvent::TaskStarted {
        origin: tools::TaskOrigin::Background,
        detached: false,
        session_id: "dummy".into(),
        task_id: "task".into(),
        tool_call_id: None,
        command: "echo ok".into(),
        description: None,
        cwd: None,
        started_at_ms: 1,
        correlation: None,
    };
    for _ in 0..2 {
        rt.apply_task_lifecycle_event(&event, &mut view).await;
    }
    assert_eq!(view.toasts.lock().unwrap().len(), 1);
    assert!(view.systems.lock().unwrap().is_empty());
}

#[tokio::test]
async fn opening_tasks_surfaces_actor_failure_instead_of_empty_list() {
    let mut rt = test_runtime();
    let mut view = RecordingView::new();
    let (tx, rx) = mpsc::unbounded_channel();
    drop(rx);
    let (_events, events_rx) = session_event_channel();
    rt.handle = SessionHandle::from_parts(
        tx,
        events_rx,
        "closed".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/closed.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    rt.dispatch_input(InputEvent::OpenTasks, &mut view).await;
    assert!(view.tasks_overlays.lock().unwrap().is_empty());
    assert!(view
        .systems
        .lock()
        .unwrap()
        .iter()
        .any(|text| text.contains("failed to list background tasks")));
}

fn test_active_route() -> shell::RouteSnapshot {
    shell::RouteSnapshot {
        route_name: "test".into(),
        model_id: "gpt-5".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "https://example.invalid/v1".into(),
            api_key: Some("k".into()),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "gpt-5".into(),
            context_window: 256_000,
            max_completion_tokens: 8_192,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
        },
        parallel_tool_calls: None,
        reasoning: false,
        startup_thinking: None,
        thinking_map: std::collections::BTreeMap::new(),
    }
}

struct NoopChildConfigResolver;

#[async_trait::async_trait]
impl shell::ChildConfigResolver for NoopChildConfigResolver {
    async fn resolve(
        &self,
        _saved: &shell::PersistedChildConfig,
    ) -> Result<shell::ChildSessionConfig, shell::ReloadConfigError> {
        Err(shell::ReloadConfigError::ConfigChanged)
    }
}

fn seed_session_file(path: &std::path::Path) {
    let line = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    std::fs::write(path, format!("{line}\n")).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_ui_tree_tasks_lists_reads_and_kills_child_task_by_owner() {
    let dir = tempfile::tempdir().expect("dir");
    let session_path = dir
        .path()
        .join("11111111-1111-4111-8111-111111111111.jsonl");
    seed_session_file(&session_path);
    let (parent_sampler, _parent_probe) = scripted_handle(vec![completed_text("ok")]);
    let launched = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let child_plan = vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "call-child-bg",
                "bash",
                r#"{"command":"echo tree-log-marker; sleep 30","description":"child bg","block_until_ms":0}"#,
            )],
        ),
        ScriptedResponse::AtRequestStart {
            started: launched.clone(),
            release: resume.clone(),
            response: Box::new(completed_text("child bg started")),
        },
    ];
    let plans = Arc::new(Mutex::new(std::collections::VecDeque::from([child_plan])));
    let wiring = test_wiring()
        .with_active_route(test_active_route())
        .with_file_op_lock(tools::FileOpLock::new())
        .with_child_config_resolver(Arc::new(NoopChildConfigResolver))
        .with_child_sampler_factory(move |_cfg| {
            let plan = plans
                .lock()
                .expect("plans")
                .pop_front()
                .unwrap_or_else(|| vec![ScriptedResponse::HangUntilCancel]);
            scripted_handle(plan).0
        })
        .with_sampler_override(parent_sampler);
    let handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        Some(session_path),
        None,
        wiring,
    )
    .await
    .expect("parent session");

    handle.begin_idle_checkpoint_for_test(1);
    let control = handle.agent_control().expect("control");
    let spawned = control
        .spawn_agent(
            "build",
            "start background task".into(),
            None,
            Some(tools::ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-build",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("spawn build");
    assert_eq!(spawned.task_name, "/root/build");

    let mut child_task = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let tasks = handle.list_tree_tasks().await.expect("list_tree_tasks");
        if let Some(found) = tasks
            .into_iter()
            .find(|t| t.owner_agent_path.as_deref() == Some("/root/build"))
        {
            child_task = Some(found);
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    let child_task = child_task.expect("child task should appear in list_tree_tasks");
    let owner_sid = child_task
        .owner_session_id
        .clone()
        .expect("owner_session_id");
    let task_id = child_task.id.clone();

    timeout(Duration::from_secs(5), launched.notified())
        .await
        .unwrap();
    handle
        .tasks()
        .unwrap()
        .restore_child_service_for_test("/root/build");
    resume.notify_one();
    // Attach after the child has replied. Its background process is still live.
    let agents = timeout(Duration::from_secs(5), async {
        loop {
            let agents = handle.agent_snapshots().await.unwrap();
            if agents
                .iter()
                .any(|a| a.session_id == owner_sid && a.status == tools::AgentStatus::Completed)
            {
                break agents;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child turn finishes before its command");
    assert!(handle.running_tasks().is_empty());
    let mut tui = TuiView::headless_for_test(120, 24);
    tui.set_subagents(&agents);
    let mut refresh = crate::session_ui::RailTaskRefresh::default();
    refresh.bind_view(&handle, &mut tui);
    tui.draw().unwrap();
    let rendered = tui.test_backend().to_string();
    assert!(
        rendered.contains("1 background task running · /tasks to view"),
        "{rendered}"
    );
    assert!(!rendered.contains("tree-log-marker"), "{rendered}");

    let mut events = handle.subscribe().unwrap();
    let mut rt = runtime_with_handle(handle);
    let mut view = RecordingView::new();
    rt.dispatch_input(InputEvent::OpenTasks, &mut view).await;
    let opens = view.tasks_overlays.lock().unwrap().clone();
    assert!(
        opens.last().is_some_and(|rows| rows.iter().any(|r| {
            r.id == task_id
                && r.owner_session_id.as_deref() == Some(owner_sid.as_str())
                && r.owner_agent_path.as_deref() == Some("/root/build")
        })),
        "OpenTasks must surface child task with owner_session_id and owner_agent_path: {opens:?}"
    );

    // Wait briefly until log contains marker, then read via TasksSelectPage
    let log_deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        rt.dispatch_input(
            InputEvent::TasksSelectPage {
                owner_session_id: Some(owner_sid.clone()),
                task_id: task_id.clone(),
                offset: 0,
            },
            &mut view,
        )
        .await;
        if view
            .task_log_pages
            .lock()
            .unwrap()
            .last()
            .is_some_and(|p| p.task_id == task_id && p.content.contains("tree-log-marker"))
        {
            break;
        }
        if std::time::Instant::now() >= log_deadline {
            panic!(
                "timed out waiting for child task log page: {:?}",
                view.task_log_pages.lock().unwrap()
            );
        }
        sleep(Duration::from_millis(20)).await;
    }

    // Kill via TasksKill with composite key
    rt.dispatch_input(
        InputEvent::TasksKill {
            owner_session_id: Some(owner_sid.clone()),
            task_id: task_id.clone(),
        },
        &mut view,
    )
    .await;
    let refreshed = view.tasks_overlays.lock().unwrap().last().cloned().unwrap();
    let killed_row = refreshed
        .iter()
        .find(|r| r.id == task_id && r.owner_session_id.as_deref() == Some(owner_sid.as_str()))
        .expect("refreshed child task row");
    assert_eq!(killed_row.phase, tools::TaskPhase::Terminal);

    timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.expect("root event stream");
            tui.apply_event(&event);
            events.finish_write();
            if matches!(&event, SessionEvent::SubagentTranscript { event, .. }
                if matches!(event.as_ref(), SessionEvent::TaskCompleted { session_id, task_id: id, .. }
                    if session_id == &owner_sid && id == &task_id)) {
                break;
            }
        }
    }).await.expect("child task completion reaches the root after the turn");
    tui.draw().unwrap();
    assert!(!tui
        .test_backend()
        .to_string()
        .contains("background task running"));

    let _ = rt.handle.shutdown_tree_with_report().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn install_prepared_session_reports_unconfirmed_agent_paths() {
    let dir = tempfile::tempdir().expect("dir");
    let old_path = dir
        .path()
        .join("22222222-2222-4222-8222-222222222221.jsonl");
    let new_path = dir
        .path()
        .join("22222222-2222-4222-8222-222222222222.jsonl");
    seed_session_file(&old_path);
    seed_session_file(&new_path);

    let release = Arc::new(Notify::new());
    release.notify_one();
    let old_wiring = test_wiring()
        .with_active_route(test_active_route())
        .with_file_op_lock(tools::FileOpLock::new())
        .with_child_config_resolver(Arc::new(NoopChildConfigResolver))
        .with_sampler_override(scripted_handle(vec![completed_text("ok")]).0)
        .with_child_sampler_factory(|_| scripted_handle(vec![ScriptedResponse::HangUntilCancel]).0)
        .with_child_observer({
            let release = Arc::clone(&release);
            move |child| {
                child.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
                    started: Arc::new(Notify::new()),
                    release: Arc::clone(&release),
                    fail_with: Some("child cleanup failed".into()),
                }));
            }
        });
    let mut old_handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(old_path),
        None,
        old_wiring,
    )
    .await
    .expect("old handle");
    old_handle.begin_idle_checkpoint_for_test(1);
    let control = old_handle.agent_control().expect("control");
    control
        .spawn_agent(
            "worker",
            "stay running".into(),
            None,
            Some(tools::ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-worker",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("spawn worker");

    let new_handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(new_path),
        None,
        test_wiring().with_sampler_override(scripted_handle(vec![completed_text("ok")]).0),
    )
    .await
    .expect("new handle");
    let new_events = new_handle.subscribe().expect("subscribe");
    let prepared = PreparedSession {
        guard: crate::session_ui::UninstalledHandleGuard::capture(new_handle),
        events: new_events,
        items: chat::HistorySnapshot::default(),
        worktree_root: None,
        worktree_warnings: Vec::new(),
    };

    let mut view = RecordingView::new();
    let (_asks_tx, mut asks_rx) = mpsc::unbounded_channel();
    let mut queue = PromptQueueView::default();
    let mut active_ask = None;
    let mut cancel_ack = None;
    let mut compact_rx = None;
    let mut rewind_rx = None;
    let mut mcp_rx = None;
    let mut mcp_cache = Vec::new();
    let mut skills_rx = None;
    let mut skill_toggle_rx = None;
    let mut skills_cache = Vec::new();
    let mut reload_rx = None;
    let mut delete_rx = None;
    let mut route_receipt = None;
    let mut route_input_queue = std::collections::VecDeque::new();
    let mut replaying_route_inputs = false;
    let mut route_input_replay_cancelled = false;
    let mut pending_line = None;
    let mut pending_rewind = None;
    let mut after_cancel = AfterCancel::None;
    let (_ev_tx, mut events) = session_event_channel();

    crate::session_ui::install_prepared_session(
        &mut old_handle,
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
        &mut reload_rx,
        &mut delete_rx,
        &mut route_receipt,
        &mut route_input_queue,
        &mut replaying_route_inputs,
        &mut route_input_replay_cancelled,
        &mut pending_line,
        &mut pending_rewind,
        &mut after_cancel,
        &mut view,
        prepared,
        None,
    )
    .await;

    let systems = view.systems.lock().unwrap().clone();
    assert!(
        systems
            .iter()
            .any(|s| s.contains("subagent cleanup unconfirmed:") && s.contains("/root/worker")),
        "expected unconfirmed agent path warning, got {systems:?}"
    );
    let _ = old_handle.shutdown_tree_with_report().await;
}

fn root_ask(
    name: &str,
) -> (
    crate::permission_ui::PermissionAsk,
    oneshot::Receiver<tools::ApprovalReply<PermissionDecision>>,
) {
    let (reply, rx) = oneshot::channel();
    let ask = crate::permission_ui::PermissionAsk {
        prompt_id: uuid::Uuid::now_v7(),
        name: name.into(),
        summary: format!("allow {name}"),
        preview: Some(tools::PermissionPreview {
            requirement: Default::default(),
            call_id: format!("call-{name}"),
            summary: format!("allow {name}"),
            display: None,
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: None,
            source_session_id: None,
            classifier_reason: None,
        }),
        grant: None,
        reply: crate::permission_ui::PermissionAskReply::Standard(reply),
    };
    (ask, rx)
}

fn subagent_ask(
    name: &str,
    path: &str,
    sid: &str,
) -> (
    crate::permission_ui::PermissionAsk,
    oneshot::Receiver<tools::ApprovalReply<PermissionDecision>>,
) {
    let (reply, rx) = oneshot::channel();
    let ask = crate::permission_ui::PermissionAsk {
        prompt_id: uuid::Uuid::now_v7(),
        name: name.into(),
        summary: format!("allow {name}"),
        preview: Some(tools::PermissionPreview {
            requirement: Default::default(),
            call_id: format!("call-{name}"),
            summary: format!("allow {name}"),
            display: None,
            source_agent_id: Some(sid.into()),
            execution_owner: None,
            source_agent_path: Some(path.into()),
            source_session_id: Some(sid.into()),
            classifier_reason: None,
        }),
        grant: None,
        reply: crate::permission_ui::PermissionAskReply::Standard(reply),
    };
    (ask, rx)
}

#[tokio::test]
async fn ctrl_c_running_root_cancels_root_ask_only_and_promotes_child_ask() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("root-p1".into());
    let mut view = RecordingView::new();

    let (r_ask, mut r_rx) = root_ask("write_file");
    let (c_ask, mut c_rx) = subagent_ask("bash", "/root/worker", "sid-worker");
    crate::session_ui::queue_permission_ask(&mut rt, &mut view, r_ask);
    crate::session_ui::queue_permission_ask(&mut rt, &mut view, c_ask);

    let code = rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    assert!(code.is_none());
    assert_eq!(
        r_rx.try_recv().expect("root ask must be cancelled"),
        tools::ApprovalReply::Decision(PermissionDecision::Cancelled)
    );
    assert!(
        c_rx.try_recv().is_err(),
        "child ask must NOT be cancelled when cancelling /root"
    );
    assert_eq!(
        rt.active_ask.as_ref().and_then(|a| a.source_agent_path()),
        Some("/root/worker"),
        "child ask must be promoted to active_ask"
    );
    assert!(
        view.permission_ask
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(name, _)| name == "bash"),
        "promoted child ask must be shown on view"
    );
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Cancel { .. })
    ));
}

#[tokio::test]
async fn ctrl_c_running_root_preserves_active_child_ask() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.queue.running_prompt_id = Some("root-p1".into());
    let mut view = RecordingView::new();

    let (c_ask, mut c_rx) = subagent_ask("bash", "/root/worker", "sid-worker");
    crate::session_ui::queue_permission_ask(&mut rt, &mut view, c_ask);

    let code = rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    assert!(code.is_none());
    assert!(
        c_rx.try_recv().is_err(),
        "active child ask must remain pending when /root turn is cancelled"
    );
    assert_eq!(
        rt.active_ask.as_ref().and_then(|a| a.source_agent_path()),
        Some("/root/worker")
    );
    assert!(
        view.permission_ask
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(name, _)| name == "bash"),
        "view must keep displaying active child permission card"
    );
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(SessionCommand::Cancel { .. })
    ));
}

#[tokio::test]
async fn ctrl_c_idle_root_with_child_asks_cancels_only_active_child_ask_without_cancelling_root() {
    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    let mut view = RecordingView::new();

    let (ask_a, mut rx_a) = subagent_ask("bash", "/root/a", "sid-a");
    let (ask_b, mut rx_b) = subagent_ask("read_file", "/root/b", "sid-b");
    crate::session_ui::queue_permission_ask(&mut rt, &mut view, ask_a);
    crate::session_ui::queue_permission_ask(&mut rt, &mut view, ask_b);

    let code = rt
        .dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;
    assert!(code.is_none());
    assert_eq!(
        rx_a.try_recv().expect("active child ask must be cancelled"),
        tools::ApprovalReply::Decision(PermissionDecision::Cancelled)
    );
    assert!(
        rx_b.try_recv().is_err(),
        "queued child ask for /root/b must NOT be cancelled"
    );
    assert_eq!(
        rt.active_ask.as_ref().and_then(|a| a.source_agent_path()),
        Some("/root/b")
    );
    assert!(
        view.permission_ask
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(name, _)| name == "read_file"),
        "queued /root/b ask must be promoted onto view"
    );
    assert!(
        rt.cancel_wait.is_none(),
        "idle /root must not enter cancel_wait"
    );
    assert!(
        cmd_rx.try_recv().is_err(),
        "idle /root must not receive SessionCommand::Cancel"
    );
    assert_eq!(view.cancelling.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_task_lifecycle_event_refreshes_tasks_overlay_for_subagent_task_events() {
    let dir = tempfile::tempdir().expect("dir");
    let session_path = dir
        .path()
        .join("33333333-3333-4333-8333-333333333331.jsonl");
    seed_session_file(&session_path);
    let (sampler, _probe) = scripted_handle(vec![completed_text("ok")]);
    let wiring = test_wiring()
        .with_active_route(test_active_route())
        .with_file_op_lock(tools::FileOpLock::new())
        .with_sampler_override(sampler);
    let handle = AgentHost::new_session_with_max_turns(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        Some(session_path),
        None,
        wiring,
    )
    .await
    .expect("session");

    let mut rt = runtime_with_handle(handle);
    let mut view = RecordingView::new();
    rt.dispatch_input(InputEvent::OpenTasks, &mut view).await;
    assert!(view.overlay_open(OverlayKind::Tasks));
    assert_eq!(view.tasks_overlays.lock().unwrap().len(), 1);

    let corr = shell::AgentEventCorrelation {
        root_session_id: "33333333-3333-4333-8333-333333333331".into(),
        parent_session_id: Some("33333333-3333-4333-8333-333333333331".into()),
        session_id: "sid-child-1".into(),
        agent_path: "/root/worker".into(),
        turn_id: Some("turn-1".into()),
        tool_call_id: None,
    };
    rt.apply_task_lifecycle_event(
        &SessionEvent::SubagentTranscript {
            written: None,
            source: None,
            generation: 0,
            agent_id: "sid-child-1".into(),
            correlation: corr.clone(),
            event: Box::new(SessionEvent::TaskStarted {
                origin: tools::TaskOrigin::Background,
                detached: false,
                session_id: "sid-child-1".into(),
                task_id: "child-task-1".into(),
                tool_call_id: None,
                command: "sleep 10".into(),
                description: None,
                cwd: None,
                started_at_ms: 1,
                correlation: Some(corr.clone()),
            }),
        },
        &mut view,
    )
    .await;
    assert_eq!(
        view.tasks_overlays.lock().unwrap().len(),
        2,
        "child TaskStarted must refresh open /tasks overlay"
    );

    rt.apply_task_lifecycle_event(
        &SessionEvent::SubagentTranscript {
            written: None,
            source: None,
            generation: 0,
            agent_id: "sid-child-1".into(),
            correlation: corr.clone(),
            event: Box::new(SessionEvent::TaskCompleted {
                session_id: "sid-child-1".into(),
                task_id: "child-task-1".into(),
                tool_call_id: None,
                label: "sleep 10".into(),
                duration_ms: 100,
                termination: tools::TerminationReason::Exited(0),
                output_drain_incomplete: false,
                cleanup_unconfirmed: false,
                log_availability: tools::LogAvailability::Available,
                summary: "ok".into(),
                correlation: Some(corr),
            }),
        },
        &mut view,
    )
    .await;
    assert_eq!(
        view.tasks_overlays.lock().unwrap().len(),
        3,
        "child TaskCompleted must refresh open /tasks overlay"
    );
    assert!(
        view.systems.lock().unwrap().is_empty(),
        "mirrored child TaskCompleted must not emit root system completion line"
    );
    let _ = rt.handle.shutdown_tree_with_report().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_delete_failure_on_unconfirmed_cleanup_keeps_ui_loop_open_for_retry() {
    let dir = tempfile::tempdir().expect("dir");
    let parent_path = dir
        .path()
        .join("44444444-4444-4444-8444-444444444441.jsonl");
    seed_session_file(&parent_path);
    let started_child = Arc::new(tokio::sync::Notify::new());
    let release_child = Arc::new(tokio::sync::Notify::new());
    let started_for_task = Arc::clone(&started_child);
    let release_for_task = Arc::clone(&release_child);
    tokio::spawn(async move {
        loop {
            started_for_task.notified().await;
            release_for_task.notify_waiters();
        }
    });
    #[allow(clippy::type_complexity)]
    let clear_child_hold: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> =
        Arc::new(Mutex::new(None));
    let clear_slot_for_hook = Arc::clone(&clear_child_hold);

    let (root_sampler, _root_probe) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
    let wiring = test_wiring()
        .with_active_route(test_active_route())
        .with_file_op_lock(tools::FileOpLock::new())
        .with_child_config_resolver(Arc::new(NoopChildConfigResolver))
        .with_sampler_override(root_sampler)
        .with_child_sampler_factory(|_| scripted_handle(vec![ScriptedResponse::HangUntilCancel]).0)
        .with_child_observer(move |child| {
            child.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
                started: Arc::clone(&started_child),
                release: Arc::clone(&release_child),
                fail_with: Some("child busy cleanup".into()),
            }));
            *clear_slot_for_hook.lock().unwrap() = Some(child.shutdown_test_hold_clearer());
        });

    let sampler = test_sampler_config();
    let handle = AgentHost::new_session(
        dir.path().to_path_buf(),
        sampler,
        Arc::new(AtomicPermission::allow_all()),
        Some(parent_path.clone()),
        wiring,
    )
    .await
    .expect("host session");

    // Begin an open parent prompt checkpoint so spawn_agent succeeds.
    let turn = handle.submit_prompt("spawn child".into()).expect("prompt");
    timeout(Duration::from_secs(2), turn.accepted)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    handle
        .agent_control()
        .unwrap()
        .spawn_agent(
            "sticky",
            "work".into(),
            None,
            Some(tools::ForkTurns::None),
            None,
            None,
            None,
            "c-sticky",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("spawn child");

    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (mut ui, input_tx, systems, _toasts, _overlay) =
        spawn_recording_ui(handle, factory, None).await;

    // 1. First /delete fails due to descendant cleanup failure -> UI prints "delete failed: ..." and STAYS OPEN!
    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    input_tx.send(InputEvent::DeleteConfirm).unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            if systems
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.starts_with("delete failed: "))
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first failed delete should emit system error");
    assert_ui_still_running(&mut ui, "unconfirmed descendant delete must keep loop open").await;
    assert!(
        parent_path.exists(),
        "parent artifact must remain on failed delete"
    );

    // 2. Clear child's failure hold and retry /delete -> succeeds cleanly with exit code 0!
    let clear = clear_child_hold.lock().unwrap().clone();
    if let Some(clear) = clear {
        clear();
    }
    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    input_tx.send(InputEvent::DeleteConfirm).unwrap();
    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("retry delete should finish UI")
        .expect("ui task");
    assert_eq!(code, 0);
    assert!(
        !parent_path.exists(),
        "parent artifact must be removed on retry delete"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_failure_exits_cleanly_when_input_channel_already_closed() {
    let dir = tempfile::tempdir().unwrap();
    let parent_path = dir
        .path()
        .join("44444444-4444-4444-8444-444444444442.jsonl");
    seed_session_file(&parent_path);
    let started_child = Arc::new(tokio::sync::Notify::new());
    let release_child = Arc::new(tokio::sync::Notify::new());
    let started_for_task = Arc::clone(&started_child);
    let release_for_task = Arc::clone(&release_child);
    tokio::spawn(async move {
        loop {
            started_for_task.notified().await;
            release_for_task.notify_waiters();
        }
    });
    #[allow(clippy::type_complexity)]
    let clear_child_hold: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> =
        Arc::new(Mutex::new(None));
    let clear_slot_for_hook = Arc::clone(&clear_child_hold);

    let (root_sampler, _root_probe) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
    let wiring = test_wiring()
        .with_active_route(test_active_route())
        .with_file_op_lock(tools::FileOpLock::new())
        .with_child_config_resolver(Arc::new(NoopChildConfigResolver))
        .with_sampler_override(root_sampler)
        .with_child_sampler_factory(|_| scripted_handle(vec![ScriptedResponse::HangUntilCancel]).0)
        .with_child_observer(move |child| {
            child.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
                started: Arc::clone(&started_child),
                release: Arc::clone(&release_child),
                fail_with: Some("descendant cleanup failed".into()),
            }));
            *clear_slot_for_hook.lock().unwrap() = Some(child.shutdown_test_hold_clearer());
        });

    let handle = AgentHost::new_session(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        Some(parent_path.clone()),
        wiring,
    )
    .await
    .expect("host session");

    let turn = handle.submit_prompt("spawn child".into()).expect("prompt");
    timeout(Duration::from_secs(2), turn.accepted)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    handle
        .agent_control()
        .unwrap()
        .spawn_agent(
            "sticky",
            "work".into(),
            None,
            Some(tools::ForkTurns::None),
            None,
            None,
            None,
            "c-sticky-closed",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("spawn child");

    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (ui, input_tx, systems, _toasts, _overlay) =
        spawn_recording_ui(handle, factory, None).await;
    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    input_tx.send(InputEvent::DeleteConfirm).unwrap();
    drop(input_tx);

    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("failed /delete with closed input_rx must exit instead of hanging")
        .expect("ui task");
    assert_eq!(code, 1);
    assert!(
        systems
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.starts_with("delete failed: ")),
        "expected delete failed system message"
    );
    let clear = clear_child_hold.lock().unwrap().clone();
    if let Some(clear) = clear {
        clear();
    }
}

#[tokio::test]
async fn actor_exit_delete_error_records_exit_warning_and_exits_with_code_1() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::Delete { respond_to } => {
                    drop(cmd_rx);
                    let _ = respond_to.send(Err("delete actor dropped".into()));
                    break;
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::Shutdown => break,
                _ => {}
            }
        }
    });
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "actor-exit-delete".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/actor-exit-delete.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let exit_warnings = view.exit_warnings.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });

    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    input_tx.send(InputEvent::DeleteConfirm).unwrap();

    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish on actor-exited delete")
        .expect("ui join");
    assert_eq!(code, 1);
    let warnings = exit_warnings.lock().expect("exit_warnings");
    assert!(
        warnings.iter().any(|w| w.contains("delete actor dropped")),
        "expected delete error in exit_warnings, got {warnings:?}"
    );
}

#[tokio::test]
async fn non_actor_exit_delete_error_with_closed_inputs_records_delete_msg_in_exit_warnings() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let delete_started = Arc::new(Notify::new());
    let delete_release = Arc::new(Notify::new());
    let started_tx = delete_started.clone();
    let release_rx = delete_release.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::Delete { respond_to } => {
                    let released = release_rx.notified();
                    tokio::pin!(released);
                    released.as_mut().enable();
                    started_tx.notify_one();
                    released.await;
                    let _ = respond_to.send(Err("disk permission denied".into()));
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::Shutdown => break,
                _ => {}
            }
        }
    });
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "non-actor-delete-err".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/non-actor-delete-err.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let exit_warnings = view.exit_warnings.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });

    input_tx.send(InputEvent::Line("/delete".into())).unwrap();
    input_tx.send(InputEvent::DeleteConfirm).unwrap();
    timeout(Duration::from_secs(2), delete_started.notified())
        .await
        .expect("delete cmd should reach actor");
    drop(input_tx);
    sleep(Duration::from_millis(20)).await;
    delete_release.notify_one();

    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish on non-actor delete fail with closed inputs")
        .expect("ui join");
    assert_eq!(code, 1);
    let warnings = exit_warnings.lock().expect("exit_warnings");
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("disk permission denied")),
        "expected delete failure msg in exit_warnings, got {warnings:?}"
    );
    assert_eq!(
        warnings
            .iter()
            .filter(|w| w.contains("delete failed"))
            .count(),
        1,
        "empty session whose /delete just failed must not retry delete_detailed(): {warnings:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_session_exit_uses_direct_delete_and_surfaces_warnings_via_view() {
    let dir = tempfile::tempdir().unwrap();
    let empty_path = dir.path().join("empty-exit.jsonl");
    seed_session_file(&empty_path);
    let handle = AgentHost::new_session(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        Some(empty_path.clone()),
        test_wiring(),
    )
    .await
    .expect("empty host session");

    let warnings = crate::session_ui::handle_exit_with_warnings(&handle, false).await;
    assert!(
        warnings.is_empty(),
        "expected clean direct delete warnings={warnings:?}"
    );
    assert!(!empty_path.exists(), "empty session file must be deleted");

    // Empty session with failing shutdown emits delete failure warning via SessionView::add_exit_warnings.
    let warn_path = dir.path().join("warn-exit.jsonl");
    seed_session_file(&warn_path);
    let warn_handle = AgentHost::new_session(
        dir.path().to_path_buf(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        Some(warn_path),
        test_wiring(),
    )
    .await
    .expect("warn host session");
    let clearer = warn_handle.shutdown_test_hold_clearer();
    let shut_release = Arc::new(Notify::new());
    shut_release.notify_one();
    warn_handle.set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
        started: Arc::new(Notify::new()),
        release: shut_release,
        fail_with: Some("injected exit shutdown error".into()),
    }));

    let mut view = RecordingView::new();
    let events = warn_handle.subscribe().unwrap();
    let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(
        Duration::from_secs(5),
        run_session_loop_with_factory(
            warn_handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        ),
    )
    .await
    .expect("slash /exit should finish");
    clearer();
    assert_eq!(code, 0);
    let captured = view.exit_warnings.lock().unwrap().clone();
    assert!(
        captured.iter().any(|w| {
            w.starts_with("session delete failed:")
                && !w.starts_with("session delete failed: session delete failed:")
                && w.contains("injected exit shutdown error")
        }),
        "expected delete failure warning via add_exit_warnings: {captured:?}"
    );
}

struct ForkUiHarness {
    tasks: Arc<tools::TaskRegistry>,
    ui: tokio::task::JoinHandle<i32>,
    input_tx: InputEventSender,
    systems: Arc<Mutex<Vec<String>>>,
    toasts: Arc<Mutex<Vec<String>>>,
    fork_overlays: Arc<Mutex<Vec<Option<Option<String>>>>>,
    worktree_details: Arc<Mutex<Vec<String>>>,
    fork_overlay_dirty: Arc<Mutex<Vec<bool>>>,
    exit_warnings: Arc<Mutex<Vec<String>>>,
    headers: Arc<Mutex<Vec<PathBuf>>>,
    bound_changes: Arc<Mutex<Vec<String>>>,
    changes_snapshots: Arc<Mutex<Vec<tools::TurnDiffSnapshot>>>,
    turn_begun: Arc<AtomicUsize>,
    turn_ended: Arc<AtomicUsize>,
    ui_ops: Arc<Mutex<Vec<Option<UiOperation>>>>,
    source_id: String,
    source_path: PathBuf,
}

async fn wait_fork_cond(mut pred: impl FnMut() -> bool, msg: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !pred() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for: {msg}"
        );
        sleep(Duration::from_millis(10)).await;
    }
}

fn fork_git(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git command should run")
}

fn init_fork_git_repo(dir: &std::path::Path) {
    assert!(fork_git(dir, &["init"]).status.success());
    assert!(fork_git(dir, &["config", "user.email", "test@example.com"])
        .status
        .success());
    assert!(fork_git(dir, &["config", "user.name", "Test User"])
        .status
        .success());
    std::fs::write(dir.join("tracked.txt"), "committed\n").unwrap();
    assert!(fork_git(dir, &["add", "tracked.txt"]).status.success());
    assert!(fork_git(dir, &["commit", "-m", "initial commit"])
        .status
        .success());
}

async fn spawn_fork_session(
    cwd: PathBuf,
    storage_root: &std::path::Path,
    responses: Vec<ScriptedResponse>,
    hosted: bool,
) -> ForkUiHarness {
    let (sampler_handle, _probe) = scripted_handle(responses);
    spawn_fork_session_with_sampler(
        cwd,
        storage_root,
        test_sampler_config(),
        test_wiring().with_sampler_override(sampler_handle),
        hosted,
    )
    .await
}

async fn spawn_fork_session_with_sampler(
    cwd: PathBuf,
    storage_root: &std::path::Path,
    sampler: SamplerConfig,
    wiring: SessionWiring,
    hosted: bool,
) -> ForkUiHarness {
    let (permission, asks_rx) = InteractivePermission::pair();
    let mut wiring = wiring.with_storage(chat::SessionStorageLayout {
        root: storage_root.to_path_buf(),
    });
    let route_memory = super::session_ui::RouteMemory::install(&mut wiring, &sampler);
    let live = Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
    let factory = super::session_ui::host_session_factory(
        cwd.clone(),
        route_memory,
        permission.clone(),
        None,
        wiring.clone(),
        live,
        Vec::new(),
    );
    let handle = AgentHost::new_session_with_max_turns(
        cwd,
        sampler.clone(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring.clone(),
    )
    .await
    .expect("spawn session");
    let source_id = handle.session_id();
    let source_path = handle.session_path();
    let events = handle.subscribe().expect("subscribe");
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    view.hosted = hosted;
    let systems = view.systems.clone();
    let toasts = view.toasts.clone();
    let fork_overlays = view.fork_overlays.clone();
    let worktree_details = view.worktree_details.clone();
    let fork_overlay_dirty = view.fork_overlay_dirty.clone();
    let tasks = handle.tasks().unwrap();
    let exit_warnings = view.exit_warnings.clone();
    let headers = view.headers.clone();
    let bound_changes = view.bound_changes.clone();
    let changes_snapshots = view.changes_snapshots.clone();
    let turn_begun = view.turn_begun.clone();
    let turn_ended = view.turn_ended.clone();
    let ui_ops = view.ui_ops.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle, events, permission, asks_rx, input_rx, None, None, sampler, wiring, factory,
            &mut view,
        )
        .await
    });
    ForkUiHarness {
        tasks,
        ui,
        input_tx,
        systems,
        toasts,
        fork_overlays,
        worktree_details,
        fork_overlay_dirty,
        exit_warnings,
        headers,
        bound_changes,
        changes_snapshots,
        turn_begun,
        turn_ended,
        ui_ops,
        source_id,
        source_path,
    }
}

async fn finish_fork_harness(h: ForkUiHarness) {
    let _ = h.input_tx.send(InputEvent::Line("/exit".into()));
    let code = timeout(Duration::from_secs(10), h.ui)
        .await
        .expect("ui exit timeout")
        .expect("ui join");
    assert_eq!(code, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_request_user_fork_first_http() {
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)
        .set_body_string("data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"))
        .mount(&server).await;
    let cwd = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut config = test_sampler_config();
    config.base_url = server.uri();
    config.provider_scope = ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5");
    config.prompt_cache.supports_prompt_cache_key = true;
    config.prompt_cache.session_header = Some("x-grok-conv-id".into());
    let h = spawn_fork_session_with_sampler(
        cwd.path().canonicalize().unwrap(),
        storage.path(),
        config,
        test_wiring(),
        false,
    )
    .await;
    h.input_tx
        .send(InputEvent::Line("parent first turn".into()))
        .unwrap();
    wait_fork_cond(
        || h.turn_ended.load(Ordering::SeqCst) >= 1,
        "parent HTTP turn ended",
    )
    .await;
    let bound = h.bound_changes.lock().unwrap().len();
    h.input_tx
        .send(InputEvent::Line("/fork --no-worktree branch".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.bound_changes.lock().unwrap().len() > bound
                && h.systems
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|s| s.contains("Forked from"))
        },
        "published fork",
    )
    .await;
    let child_id = h.bound_changes.lock().unwrap().last().unwrap().clone();
    assert_ne!(child_id, h.source_id);
    let ended = h.turn_ended.load(Ordering::SeqCst);
    h.input_tx
        .send(InputEvent::Line("fork first turn".into()))
        .unwrap();
    wait_fork_cond(
        || h.turn_ended.load(Ordering::SeqCst) > ended,
        "first HTTP turn after fork",
    )
    .await;
    let requests = server.received_requests().await.unwrap();
    let keys = |id: &str| {
        requests
            .iter()
            .filter(|r| {
                r.headers
                    .get("x-grok-conv-id")
                    .and_then(|v| v.to_str().ok())
                    == Some(id)
            })
            .map(|r| {
                r.body_json::<serde_json::Value>().unwrap()["prompt_cache_key"]
                    .as_str()
                    .expect("body key")
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };
    let expected = format!("{}:m:gpt-5", h.source_id);
    assert_eq!(keys(&h.source_id), std::slice::from_ref(&expected));
    assert_eq!(keys(&child_id), [expected]);
    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_command_forks_live_session_in_place_preserves_source_and_initializes_changes() {
    let cwd_dir = tempfile::tempdir().unwrap();
    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();
    let cwd = std::fs::canonicalize(cwd_dir.path()).unwrap();

    let h = spawn_fork_session(cwd, &storage_root, vec![completed_text("hello")], false).await;
    h.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(
        || h.turn_ended.load(Ordering::SeqCst) >= 1,
        "first turn end",
    )
    .await;

    let source_bytes_before = std::fs::read(&h.source_path).unwrap();
    let initial_bound = h.bound_changes.lock().unwrap().len();

    h.input_tx
        .send(InputEvent::Line("/fork --no-worktree My branch".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.bound_changes.lock().unwrap().len() > initial_bound
                && h.systems
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|msg| msg.contains("Forked from"))
        },
        "fork completed and published notice",
    )
    .await;

    let bound = h.bound_changes.lock().unwrap().clone();
    let forked_id = bound.last().unwrap().clone();
    assert_ne!(forked_id, h.source_id);

    let snapshots = h.changes_snapshots.lock().unwrap().clone();
    let ready_for_fork = snapshots.iter().any(|snap| {
        snap.parent_session_id == forked_id
            && snap.availability == tools::ChangesAvailability::Ready
    });
    assert!(
        ready_for_fork,
        "expected a ready turn diff for forked session {forked_id}: {snapshots:?}"
    );

    let systems = h.systems.lock().unwrap().clone();
    assert!(
        systems
            .iter()
            .any(|msg| msg.contains(&h.source_id) && msg.contains("Forked from")),
        "expected fork confirmation citing {}: {systems:?}",
        h.source_id
    );

    let layout = chat::SessionStorageLayout {
        root: storage_root.clone(),
    };
    let forked_path = chat::SessionTransactions::new(layout)
        .resolve_path(&forked_id)
        .unwrap();
    assert_eq!(
        chat::session_picker_title(&forked_path).as_deref(),
        Some("My branch")
    );

    let source_bytes_after = std::fs::read(&h.source_path).unwrap();
    assert_eq!(
        source_bytes_before, source_bytes_after,
        "source session transcript must remain untouched"
    );
    assert_ne!(
        chat::session_picker_title(&h.source_path).as_deref(),
        Some("My branch")
    );

    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_without_title_inherits_source_title() {
    let cwd_dir = tempfile::tempdir().unwrap();
    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();
    let cwd = std::fs::canonicalize(cwd_dir.path()).unwrap();

    let h = spawn_fork_session(cwd, &storage_root, vec![completed_text("hello")], false).await;
    h.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(
        || h.turn_ended.load(Ordering::SeqCst) >= 1,
        "first turn end",
    )
    .await;

    h.input_tx
        .send(InputEvent::Line("/rename Original Title".into()))
        .unwrap();
    wait_fork_cond(
        || chat::session_picker_title(&h.source_path).as_deref() == Some("Original Title"),
        "source rename persisted",
    )
    .await;

    let initial_bound = h.bound_changes.lock().unwrap().len();
    h.input_tx
        .send(InputEvent::Line("/fork --no-worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.bound_changes.lock().unwrap().len() > initial_bound
                && h.systems
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|msg| msg.contains("Forked from"))
        },
        "fork completed and published notice",
    )
    .await;

    let forked_id = h.bound_changes.lock().unwrap().last().unwrap().clone();
    assert_ne!(forked_id, h.source_id);

    let layout = chat::SessionStorageLayout {
        root: storage_root.clone(),
    };
    let txns = chat::SessionTransactions::new(layout);
    let forked_path = txns.resolve_path(&forked_id).unwrap();
    assert_eq!(
        chat::session_picker_title(&forked_path).as_deref(),
        Some("Original Title (fork)")
    );
    assert_eq!(
        chat::read_manifest_parent_session_id(&forked_path).as_deref(),
        Some(h.source_id.as_str())
    );
    assert_eq!(
        chat::session_picker_title(&h.source_path).as_deref(),
        Some("Original Title")
    );

    // Forking the already "(fork)"-suffixed session without title does not stack "(fork)".
    let second_bound = h.bound_changes.lock().unwrap().len();
    let second_notice = format!("Forked from {forked_id} ");
    h.input_tx
        .send(InputEvent::Line("/fork --no-worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.bound_changes.lock().unwrap().len() > second_bound
                && h.systems
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|msg| msg.starts_with(&second_notice))
        },
        "second fork completed",
    )
    .await;
    let second_fork_id = h.bound_changes.lock().unwrap().last().unwrap().clone();
    assert_ne!(second_fork_id, forked_id);
    let second_fork_path = txns.resolve_path(&second_fork_id).unwrap();
    assert_eq!(
        chat::session_picker_title(&second_fork_path).as_deref(),
        Some("Original Title (fork)")
    );
    assert_eq!(
        chat::read_manifest_parent_session_id(&second_fork_path).as_deref(),
        Some(forked_id.as_str())
    );

    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_into_git_worktree_creates_clean_checkout_and_switches_cwd() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
    init_fork_git_repo(&repo);
    std::fs::write(repo.join("tracked.txt"), "dirty edit\n").unwrap();
    std::fs::write(repo.join("untracked.txt"), "scratch\n").unwrap();

    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();

    let h = spawn_fork_session(
        repo.clone(),
        &storage_root,
        vec![completed_text("hello")],
        false,
    )
    .await;
    h.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(
        || h.turn_ended.load(Ordering::SeqCst) >= 1,
        "first turn end",
    )
    .await;

    let initial_bound = h.bound_changes.lock().unwrap().len();
    h.input_tx
        .send(InputEvent::Line("/fork --worktree WT branch".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.bound_changes.lock().unwrap().len() > initial_bound
                && h.systems
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|msg| msg.contains("Forked from"))
        },
        "worktree fork completed and published notice",
    )
    .await;

    let wt_base = storage_root.join(".tandrio").join("worktrees");
    let headers = h.headers.lock().unwrap().clone();
    let switched_cwd = headers.last().expect("header updated on fork").clone();
    assert!(
        switched_cwd.starts_with(&wt_base),
        "expected switched cwd inside {}: {switched_cwd:?}",
        wt_base.display()
    );
    assert_eq!(
        std::fs::read_to_string(switched_cwd.join("tracked.txt")).unwrap(),
        "committed\n"
    );
    assert!(!switched_cwd.join("untracked.txt").exists());

    let src_head = String::from_utf8_lossy(&fork_git(&repo, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let wt_head = String::from_utf8_lossy(&fork_git(&switched_cwd, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    assert_eq!(src_head, wt_head);

    let systems = h.systems.lock().unwrap().clone();
    assert!(
        systems.iter().any(|msg| {
            msg.contains(&h.source_id)
                && msg.contains(&switched_cwd.display().to_string())
                && msg.contains("git worktree remove")
                && msg.contains(&format!("return from {} via /resume", repo.display()))
                && msg.contains(&format!("uncommitted changes stay in {}", repo.display()))
        }),
        "expected confirmation citing source id {}, worktree path {}, cleanup, return hint, and dirty notice: {systems:?}",
        h.source_id,
        switched_cwd.display()
    );

    let forked_id = h.bound_changes.lock().unwrap().last().unwrap().clone();
    let forked_path =
        chat::SessionTransactions::new(chat::SessionStorageLayout { root: storage_root })
            .resolve_path(&forked_id)
            .unwrap();
    assert_eq!(
        chat::read_manifest_parent_session_id(&forked_path).as_deref(),
        Some(h.source_id.as_str())
    );

    finish_fork_harness(h).await;
    let _ = crate::worktree::remove_worktree(&repo, &switched_cwd);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_in_git_repo_without_flag_opens_picker_and_confirm_proceeds() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
    init_fork_git_repo(&repo);

    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();

    let h = spawn_fork_session(
        repo.clone(),
        &storage_root,
        vec![completed_text("hello")],
        true,
    )
    .await;
    h.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(
        || h.turn_ended.load(Ordering::SeqCst) >= 1,
        "first turn end",
    )
    .await;

    h.input_tx
        .send(InputEvent::Line("/fork Picked title".into()))
        .unwrap();
    wait_fork_cond(
        || !h.fork_overlays.lock().unwrap().is_empty(),
        "fork picker overlay opened",
    )
    .await;
    assert_eq!(
        h.fork_overlays.lock().unwrap().as_slice(),
        &[Some(Some("Picked title".to_string()))]
    );
    assert_eq!(h.fork_overlay_dirty.lock().unwrap().as_slice(), &[false]);

    let initial_bound = h.bound_changes.lock().unwrap().len();
    h.input_tx
        .send(InputEvent::ForkConfirm {
            kind: crate::ui::WorktreeChoiceKind::Fork,
            worktree: false,
            remember: None,
            title: Some("Picked title".into()),
        })
        .unwrap();
    wait_fork_cond(
        || {
            h.bound_changes.lock().unwrap().len() > initial_bound
                && h.toasts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|msg| msg.contains("Forked from"))
        },
        "fork confirmed and published notice",
    )
    .await;
    assert!(!h
        .systems
        .lock()
        .unwrap()
        .iter()
        .any(|msg| msg.contains("Forked from")));

    let forked_id = h.bound_changes.lock().unwrap().last().unwrap().clone();
    assert_ne!(forked_id, h.source_id);
    let layout = chat::SessionStorageLayout { root: storage_root };
    let forked_path = chat::SessionTransactions::new(layout)
        .resolve_path(&forked_id)
        .unwrap();
    assert_eq!(
        chat::session_picker_title(&forked_path).as_deref(),
        Some("Picked title")
    );

    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_rejects_empty_session() {
    let cwd_dir = tempfile::tempdir().unwrap();
    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();
    let cwd = std::fs::canonicalize(cwd_dir.path()).unwrap();

    let h = spawn_fork_session(cwd, &storage_root, vec![], false).await;
    h.input_tx
        .send(InputEvent::Line("/fork --no-worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.systems
                .lock()
                .unwrap()
                .iter()
                .any(|s| s == "cannot fork an empty session. Send a prompt before forking.")
        },
        "empty session rejection message",
    )
    .await;
    assert_eq!(h.bound_changes.lock().unwrap().len(), 1);

    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_rejects_busy_turn_without_cancelling() {
    let cwd_dir = tempfile::tempdir().unwrap();
    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();
    let cwd = std::fs::canonicalize(cwd_dir.path()).unwrap();

    let h = spawn_fork_session(
        cwd,
        &storage_root,
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "call-wait",
                    "bash",
                    r#"{"command":"sleep 0.4 && echo done","description":"wait"}"#,
                )],
            ),
            completed_text("turn finished"),
        ],
        false,
    )
    .await;
    h.input_tx.send(InputEvent::Line("run".into())).unwrap();
    wait_fork_cond(|| h.turn_begun.load(Ordering::SeqCst) >= 1, "turn begun").await;

    h.input_tx
        .send(InputEvent::Line("/fork --no-worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.systems
                .lock()
                .unwrap()
                .iter()
                .any(|s| s == "cannot fork while a turn or queued prompt is pending. Wait for it to finish and try again.")
        },
        "busy turn fork rejection",
    )
    .await;

    wait_fork_cond(
        || h.turn_ended.load(Ordering::SeqCst) >= 1,
        "turn finished cleanly",
    )
    .await;
    assert_eq!(h.bound_changes.lock().unwrap().len(), 1);

    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_allows_pending_completion_without_starting_a_prompt() {
    let cwd = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let h = spawn_fork_session(
        cwd.path().canonicalize().unwrap(),
        &storage.path().canonicalize().unwrap(),
        vec![completed_text("hello")],
        false,
    )
    .await;
    h.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(|| h.turn_ended.load(Ordering::SeqCst) == 1, "first turn").await;
    // A rewind removed the notice for a task whose process already exited.
    let id = h.tasks.insert_test_task(
        "echo done",
        Arc::new(Mutex::new(String::new())),
        tools::TaskStatus::Exited(0),
    );
    h.tasks.force_reclaim_undelivered_slot(&id);
    assert_eq!(h.tasks.undelivered_count(), 1);
    h.input_tx
        .send(InputEvent::Line("/fork --no-worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.systems
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.contains("Forked from"))
        },
        "fork completed",
    )
    .await;
    assert_eq!(h.turn_begun.load(Ordering::SeqCst), 1);
    assert_eq!(h.tasks.undelivered_count(), 1);
    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_rejects_running_background_task() {
    let cwd_dir = tempfile::tempdir().unwrap();
    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();
    let cwd = std::fs::canonicalize(cwd_dir.path()).unwrap();

    let started = Arc::new(Notify::new());
    let (answer, events) = oneshot::channel();
    let h = spawn_fork_session(
        cwd,
        &storage_root,
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "call-bg",
                    "bash",
                    r#"{"command":"sleep 30","description":"bg task","block_until_ms":0}"#,
                )],
            ),
            ScriptedResponse::DeferredEvents {
                started: started.clone(),
                events,
            },
        ],
        false,
    )
    .await;
    h.input_tx
        .send(InputEvent::Line("start bg".into()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let id = h.tasks.running_snapshots()[0].id.clone();
    let content = serde_json::json!({"answer":"bg running", "retain_task_ids":[id]}).to_string();
    answer
        .send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant(content, vec![]),
        }])
        .unwrap();
    wait_fork_cond(|| h.turn_ended.load(Ordering::SeqCst) >= 1, "turn 1 done").await;
    assert!(h.tasks.is_retained(&id));

    h.input_tx
        .send(InputEvent::Line("/fork --no-worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.systems
                .lock()
                .unwrap()
                .iter()
                .any(|s| s == "cannot fork while background tasks are running. Wait for it to finish and try again.")
        },
        "background task fork rejection",
    )
    .await;
    // This view cannot show the /new confirmation. It must keep the
    // session and its running command intact instead of assuming consent.
    h.input_tx
        .send(InputEvent::Line("/new --no-worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.systems
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.contains("Starting a new session would stop"))
        },
        "active background task prevented an unconfirmed session switch",
    )
    .await;
    assert!(h.tasks.has_active_tasks());
    assert_eq!(h.bound_changes.lock().unwrap().len(), 1);

    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_worktree_flag_outside_git_repo_errors() {
    let cwd_dir = tempfile::tempdir().unwrap();
    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();
    let cwd = std::fs::canonicalize(cwd_dir.path()).unwrap();

    let h = spawn_fork_session(cwd, &storage_root, vec![completed_text("hello")], false).await;
    h.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(
        || h.turn_ended.load(Ordering::SeqCst) >= 1,
        "first turn end",
    )
    .await;

    h.input_tx
        .send(InputEvent::Line("/fork --worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.systems
                .lock()
                .unwrap()
                .iter()
                .any(|s| s == "cannot create worktree: not in a git repository. Open a Git repository or omit --worktree.")
        },
        "non-git worktree error",
    )
    .await;
    assert_eq!(h.bound_changes.lock().unwrap().len(), 1);

    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_rolls_back_worktree_when_fork_history_fails() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
    init_fork_git_repo(&repo);

    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();

    let h = spawn_fork_session(
        repo.clone(),
        &storage_root,
        vec![completed_text("hello")],
        false,
    )
    .await;
    h.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(
        || h.turn_ended.load(Ordering::SeqCst) >= 1,
        "first turn end",
    )
    .await;

    // Remove the backing session file so `fork_history` fails after worktree creation.
    std::fs::remove_file(&h.source_path).unwrap();

    h.input_tx
        .send(InputEvent::Line("/fork --worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.ui_ops
                .lock()
                .unwrap()
                .contains(&Some(UiOperation::Forking))
                && h.ui_ops.lock().unwrap().last() == Some(&None)
                && !h.systems.lock().unwrap().is_empty()
        },
        "fork failed and cleared UI operation",
    )
    .await;

    let wt_base = storage_root.join(".tandrio").join("worktrees");
    if wt_base.exists() {
        let entries: Vec<_> = std::fs::read_dir(&wt_base).unwrap().collect();
        assert!(
            entries.is_empty(),
            "expected worktree bucket to be rolled back cleanly, found: {entries:?}"
        );
    }

    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_picker_cancel_leaves_session_unchanged() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
    init_fork_git_repo(&repo);

    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();

    let h = spawn_fork_session(
        repo.clone(),
        &storage_root,
        vec![completed_text("hello")],
        true,
    )
    .await;
    h.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(
        || h.turn_ended.load(Ordering::SeqCst) >= 1,
        "first turn end",
    )
    .await;

    h.input_tx.send(InputEvent::Line("/fork".into())).unwrap();
    wait_fork_cond(
        || !h.fork_overlays.lock().unwrap().is_empty(),
        "fork picker overlay opened",
    )
    .await;

    h.input_tx.send(InputEvent::ForkCancel).unwrap();
    wait_fork_cond(
        || h.fork_overlays.lock().unwrap().last() == Some(&None),
        "fork picker overlay closed",
    )
    .await;

    assert_eq!(h.bound_changes.lock().unwrap().len(), 1);
    let wt_base = storage_root.join(".tandrio").join("worktrees");
    assert!(!wt_base.exists());

    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_into_worktree_from_untracked_subdir_errors_and_rolls_back() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
    init_fork_git_repo(&repo);
    let untracked_sub = repo.join("untracked-subdir");
    std::fs::create_dir_all(&untracked_sub).unwrap();

    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();

    let h = spawn_fork_session(
        untracked_sub,
        &storage_root,
        vec![completed_text("hello")],
        false,
    )
    .await;
    h.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(
        || h.turn_ended.load(Ordering::SeqCst) >= 1,
        "first turn end",
    )
    .await;

    h.input_tx
        .send(InputEvent::Line("/fork --worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.systems
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.contains("worktree missing working directory"))
        },
        "untracked subdir worktree error",
    )
    .await;

    assert_eq!(h.bound_changes.lock().unwrap().len(), 1);
    let wt_base = storage_root.join(".tandrio").join("worktrees");
    if wt_base.exists() {
        let entries: Vec<_> = std::fs::read_dir(&wt_base).unwrap().collect();
        assert!(entries.is_empty(), "expected clean rollback: {entries:?}");
    }

    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_does_not_inherit_source_session_temporary_bash_grants() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
    init_fork_git_repo(&repo);

    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();
    let layout = chat::SessionStorageLayout {
        root: storage_root.clone(),
    };

    let cmd_json = r#"{"command":"printf 'ran\n' > fork-perm-check.txt"}"#;
    let sampler = test_sampler_config();
    let (source_sampler, _source_probe) = scripted_handle(vec![
        completed_with_calls("", vec![tool_call("b1", "bash", cmd_json)]),
        completed_text("first"),
        completed_with_calls("", vec![tool_call("b2", "bash", cmd_json)]),
        completed_text("second"),
    ]);
    let (fork_sampler, _fork_probe) = scripted_handle(vec![
        completed_with_calls("", vec![tool_call("b3", "bash", cmd_json)]),
        completed_text("third"),
    ]);
    let (permission, asks_rx) = InteractivePermission::pair();
    let mut source_wiring = test_wiring()
        .with_storage(layout.clone())
        .with_sampler_override(source_sampler);
    let _ = super::session_ui::RouteMemory::install(&mut source_wiring, &sampler);
    let mut factory_wiring = test_wiring()
        .with_storage(layout)
        .with_sampler_override(fork_sampler);
    let route_memory = super::session_ui::RouteMemory::install(&mut factory_wiring, &sampler);
    let live = Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
    let factory = super::session_ui::host_session_factory(
        repo.clone(),
        route_memory,
        permission.clone(),
        None,
        factory_wiring,
        live,
        Vec::new(),
    );
    let handle = AgentHost::new_session_with_max_turns(
        repo.clone(),
        sampler.clone(),
        permission.scoped_for_session(),
        None,
        None,
        source_wiring.clone(),
    )
    .await
    .expect("spawn session");
    let events = handle.subscribe().expect("subscribe");
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let permission_ask = view.permission_ask.clone();
    let headers = view.headers.clone();
    let bound_changes = view.bound_changes.clone();
    let systems = view.systems.clone();
    let turn_ended = view.turn_ended.clone();

    let ui_permission = permission.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            ui_permission,
            asks_rx,
            input_rx,
            None,
            None,
            sampler,
            source_wiring,
            factory,
            &mut view,
        )
        .await
    });

    // Turn 1: source session prompts for bash, user grants for this session ("a").
    input_tx.send(InputEvent::Line("run once".into())).unwrap();
    wait_fork_cond(
        || permission_ask.lock().unwrap().is_some(),
        "source session permission ask",
    )
    .await;
    wait_fork_cond(
        || permission.presented_prompt().is_some(),
        "presented permission",
    )
    .await;
    input_tx.send(permission.capture_line("a")).unwrap();
    wait_fork_cond(|| turn_ended.load(Ordering::SeqCst) >= 1, "first turn end").await;
    assert!(repo.join("fork-perm-check.txt").exists());

    // Turn 2: same command in source session is allowed without prompting.
    std::fs::remove_file(repo.join("fork-perm-check.txt")).unwrap();
    input_tx.send(InputEvent::Line("run twice".into())).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while turn_ended.load(Ordering::SeqCst) < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "second turn end timed out: turn_ended={}, permission_ask={:?}, systems={:?}",
            turn_ended.load(Ordering::SeqCst),
            permission_ask.lock().unwrap(),
            systems.lock().unwrap()
        );
        sleep(Duration::from_millis(10)).await;
    }
    assert!(repo.join("fork-perm-check.txt").exists());
    assert!(permission_ask.lock().unwrap().is_none());

    // Fork into a clean worktree.
    let initial_bound = bound_changes.lock().unwrap().len();
    input_tx
        .send(InputEvent::Line("/fork --worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            bound_changes.lock().unwrap().len() > initial_bound
                && systems
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|msg| msg.contains("Forked from"))
        },
        "fork completed",
    )
    .await;
    let switched_cwd = headers.lock().unwrap().last().unwrap().clone();

    // Turn 3: forked session must prompt again instead of reusing source AllowSession grant.
    input_tx
        .send(InputEvent::Line("run in fork".into()))
        .unwrap();
    wait_fork_cond(
        || permission_ask.lock().unwrap().is_some(),
        "forked session must prompt for bash again",
    )
    .await;
    wait_fork_cond(
        || permission.presented_prompt().is_some(),
        "presented permission",
    )
    .await;
    input_tx.send(permission.capture_line("n")).unwrap();
    wait_fork_cond(|| turn_ended.load(Ordering::SeqCst) >= 3, "third turn end").await;
    assert!(
        !switched_cwd.join("fork-perm-check.txt").exists(),
        "denied bash command must not have executed in forked worktree"
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(10), ui)
        .await
        .expect("ui exit timeout")
        .expect("ui join");
    assert_eq!(code, 0);
    let _ = crate::worktree::remove_worktree(&repo, &switched_cwd);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_picker_marks_dirty_git_repo_and_rejects_pending_permission_prompt() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
    init_fork_git_repo(&repo);

    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();
    let layout = chat::SessionStorageLayout {
        root: storage_root.clone(),
    };

    let cmd_json = r#"{"command":"printf 'ok\n'"}"#;
    let sampler = test_sampler_config();
    let (sampler_handle, _probe) = scripted_handle(vec![
        completed_text("hello"),
        completed_with_calls("", vec![tool_call("b1", "bash", cmd_json)]),
        completed_text("done"),
    ]);
    let (permission, asks_rx) = InteractivePermission::pair();
    let mut wiring = test_wiring()
        .with_storage(layout)
        .with_sampler_override(sampler_handle);
    let route_memory = super::session_ui::RouteMemory::install(&mut wiring, &sampler);
    let live = Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
    let factory = super::session_ui::host_session_factory(
        repo.clone(),
        route_memory,
        permission.clone(),
        None,
        wiring.clone(),
        live,
        Vec::new(),
    );
    let handle = AgentHost::new_session_with_max_turns(
        repo.clone(),
        sampler.clone(),
        permission.scoped_for_session(),
        None,
        None,
        wiring.clone(),
    )
    .await
    .expect("spawn session");
    let events = handle.subscribe().expect("subscribe");
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    view.hosted = true;
    let fork_overlays = view.fork_overlays.clone();
    let fork_overlay_dirty = view.fork_overlay_dirty.clone();
    let permission_ask = view.permission_ask.clone();
    let toasts = view.toasts.clone();
    let turn_ended = view.turn_ended.clone();

    let ui_permission = permission.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            ui_permission,
            asks_rx,
            input_rx,
            None,
            None,
            sampler,
            wiring,
            factory,
            &mut view,
        )
        .await
    });

    input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(|| turn_ended.load(Ordering::SeqCst) >= 1, "first turn end").await;

    // Clean repo -> picker receives dirty = false.
    input_tx.send(InputEvent::Line("/fork".into())).unwrap();
    wait_fork_cond(
        || !fork_overlay_dirty.lock().unwrap().is_empty(),
        "clean fork picker",
    )
    .await;
    assert_eq!(fork_overlay_dirty.lock().unwrap().as_slice(), &[false]);
    input_tx.send(InputEvent::ForkCancel).unwrap();
    wait_fork_cond(
        || fork_overlays.lock().unwrap().last() == Some(&None),
        "picker closed",
    )
    .await;

    // Dirty repo -> picker receives dirty = true.
    std::fs::write(repo.join("tracked.txt"), "dirty\n").unwrap();
    input_tx.send(InputEvent::Line("/fork".into())).unwrap();
    wait_fork_cond(
        || fork_overlay_dirty.lock().unwrap().len() >= 2,
        "dirty fork picker",
    )
    .await;
    assert_eq!(
        fork_overlay_dirty.lock().unwrap().as_slice(),
        &[false, true]
    );
    input_tx.send(InputEvent::ForkCancel).unwrap();
    wait_fork_cond(
        || fork_overlays.lock().unwrap().len() >= 4,
        "dirty picker closed",
    )
    .await;

    // Pending permission prompt -> ForkConfirm rejects explicitly.
    input_tx.send(InputEvent::Line("run bash".into())).unwrap();
    wait_fork_cond(
        || permission_ask.lock().unwrap().is_some(),
        "permission ask active",
    )
    .await;
    input_tx
        .send(InputEvent::ForkConfirm {
            kind: crate::ui::WorktreeChoiceKind::Fork,
            worktree: false,
            remember: None,
            title: None,
        })
        .unwrap();
    wait_fork_cond(
        || {
            toasts
                .lock()
                .unwrap()
                .iter()
                .any(|msg| msg.contains("permission prompt is pending"))
        },
        "ForkConfirm rejected while permission prompt pending",
    )
    .await;

    // Deny permission so turn ends cleanly, then exit.
    wait_fork_cond(
        || permission.presented_prompt().is_some(),
        "presented prompt",
    )
    .await;
    input_tx.send(permission.capture_line("n")).unwrap();
    wait_fork_cond(|| turn_ended.load(Ordering::SeqCst) >= 2, "turn 2 end").await;

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(10), ui)
        .await
        .expect("ui exit timeout")
        .expect("ui join");
    assert_eq!(code, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_managed_worktree_session_cleans_clean_and_warns_on_dirty() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
    init_fork_git_repo(&repo);

    // 1. Clean managed worktree session deleted via `/delete` -> auto-removed with no warning.
    let storage_dir1 = tempfile::tempdir().unwrap();
    let storage_root1 = std::fs::canonicalize(storage_dir1.path()).unwrap();
    let h1 = spawn_fork_session(
        repo.clone(),
        &storage_root1,
        vec![completed_text("hello")],
        false,
    )
    .await;
    h1.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(|| h1.turn_ended.load(Ordering::SeqCst) >= 1, "turn 1").await;
    h1.input_tx
        .send(InputEvent::Line("/fork --worktree clean-wt".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h1.systems
                .lock()
                .unwrap()
                .iter()
                .any(|msg| msg.contains("Forked from"))
        },
        "clean worktree fork",
    )
    .await;
    let wt1_cwd = h1.headers.lock().unwrap().last().unwrap().clone();
    assert!(wt1_cwd.is_dir());
    let exit_warnings1 = h1.exit_warnings.clone();
    h1.input_tx.send(InputEvent::DeleteConfirm).unwrap();
    let code1 = timeout(Duration::from_secs(10), h1.ui)
        .await
        .expect("delete exit")
        .expect("join");
    assert_eq!(code1, 0);
    assert!(!wt1_cwd.exists(), "clean worktree must be auto-removed");
    assert!(
        exit_warnings1.lock().unwrap().is_empty(),
        "clean delete should not warn: {:?}",
        exit_warnings1.lock().unwrap()
    );

    // 2. Dirty managed worktree session deleted via `/delete` -> retained with actionable warning.
    let storage_dir2 = tempfile::tempdir().unwrap();
    let storage_root2 = std::fs::canonicalize(storage_dir2.path()).unwrap();
    let h2 = spawn_fork_session(
        repo.clone(),
        &storage_root2,
        vec![completed_text("hello")],
        false,
    )
    .await;
    h2.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(|| h2.turn_ended.load(Ordering::SeqCst) >= 1, "turn 1").await;
    h2.input_tx
        .send(InputEvent::Line("/fork --worktree dirty-wt".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h2.systems
                .lock()
                .unwrap()
                .iter()
                .any(|msg| msg.contains("Forked from"))
        },
        "dirty worktree fork",
    )
    .await;
    let wt2_cwd = h2.headers.lock().unwrap().last().unwrap().clone();
    std::fs::write(wt2_cwd.join("wip.txt"), "uncommitted\n").unwrap();
    let exit_warnings2 = h2.exit_warnings.clone();
    h2.input_tx.send(InputEvent::DeleteConfirm).unwrap();
    let code2 = timeout(Duration::from_secs(10), h2.ui)
        .await
        .expect("delete exit")
        .expect("join");
    assert_eq!(code2, 0);
    assert!(wt2_cwd.is_dir(), "dirty worktree must be retained");
    let warnings = exit_warnings2.lock().unwrap().clone();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("retained worktree") && w.contains("git worktree remove")),
        "expected retained worktree warning: {warnings:?}"
    );
    let _ = crate::worktree::remove_worktree(&repo, &wt2_cwd);
}

async fn spawn_fork_session_with_config(
    cwd: PathBuf,
    storage_root: &std::path::Path,
    config_path: PathBuf,
    hosted: bool,
) -> ForkUiHarness {
    let (sampler_handle, _probe) = scripted_handle(vec![completed_text("ok")]);
    let sampler = test_sampler_config();
    let (permission, asks_rx) = InteractivePermission::pair();
    let mut wiring = test_wiring()
        .with_sampler_override(sampler_handle)
        .with_storage(chat::SessionStorageLayout {
            root: storage_root.to_path_buf(),
        });
    let route_memory = super::session_ui::RouteMemory::install(&mut wiring, &sampler);
    let live = Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
    let factory = super::session_ui::host_session_factory(
        cwd.clone(),
        route_memory.clone(),
        permission.clone(),
        None,
        wiring.clone(),
        live.clone(),
        Vec::new(),
    );
    // The host takes the shared override once per session, including /clear.
    let replacement = wiring.clone();
    let factory: SessionFactory = Arc::new(move |target| {
        let sampler = scripted_handle(vec![completed_text("ok")]).0;
        replacement.clone().with_sampler_override(sampler);
        factory(target)
    });
    let handle = AgentHost::new_session_with_max_turns(
        cwd,
        sampler.clone(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring,
    )
    .await
    .expect("spawn session");
    let source_id = handle.session_id();
    let source_path = handle.session_path();
    let events = handle.subscribe().expect("subscribe");
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    view.hosted = hosted;
    let systems = view.systems.clone();
    let toasts = view.toasts.clone();
    let fork_overlays = view.fork_overlays.clone();
    let worktree_details = view.worktree_details.clone();
    let fork_overlay_dirty = view.fork_overlay_dirty.clone();
    let tasks = handle.tasks().unwrap();
    let exit_warnings = view.exit_warnings.clone();
    let headers = view.headers.clone();
    let bound_changes = view.bound_changes.clone();
    let changes_snapshots = view.changes_snapshots.clone();
    let turn_begun = view.turn_begun.clone();
    let turn_ended = view.turn_ended.clone();
    let ui_ops = view.ui_ops.clone();
    let ui = tokio::spawn(async move {
        super::session_ui::run_session_loop_with_max_turns(
            handle,
            events,
            permission,
            asks_rx,
            Some(input_rx),
            None,
            None,
            sampler,
            None,
            factory,
            Some(config_path),
            FollowUpBehavior::Queue,
            None,
            None,
            live,
            ThemePreference::Oscura,
            RunEditCards::Expanded,
            ShowTimestamps::On,
            route_memory,
            None,
            None,
            crate::WorktreeConfig::default(),
            Vec::new(),
            &mut view,
        )
        .await
    });
    ForkUiHarness {
        tasks,
        ui,
        input_tx,
        systems,
        toasts,
        fork_overlays,
        worktree_details,
        fork_overlay_dirty,
        exit_warnings,
        headers,
        bound_changes,
        changes_snapshots,
        turn_begun,
        turn_ended,
        ui_ops,
        source_id,
        source_path,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_command_choice_card_persists_preference_and_shares_with_fork() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
    init_fork_git_repo(&repo);

    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();
    let config_path = storage_root.join(".tandrio").join("config.toml");
    std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    std::fs::write(&config_path, "model = \"gpt-5\"\n").unwrap();

    let h = spawn_fork_session_with_config(repo.clone(), &storage_root, config_path.clone(), true)
        .await;
    wait_fork_cond(
        || !h.bound_changes.lock().unwrap().is_empty(),
        "initial bind",
    )
    .await;

    // `/clear` remains strictly in-place even in a git repo.
    h.input_tx.send(InputEvent::Line("turn1".into())).unwrap();
    wait_fork_cond(|| h.turn_ended.load(Ordering::SeqCst) >= 1, "turn 1").await;
    h.input_tx.send(InputEvent::Line("/clear".into())).unwrap();
    wait_fork_cond(|| h.bound_changes.lock().unwrap().len() >= 2, "/clear bind").await;
    assert!(
        !h.fork_overlays.lock().unwrap().iter().any(Option::is_some),
        "/clear must never open the worktree choice card"
    );

    // `/new` in a git repo opens the choice card even when the session is empty.
    h.input_tx.send(InputEvent::Line("/new".into())).unwrap();
    wait_fork_cond(
        || h.fork_overlays.lock().unwrap().iter().any(Option::is_some),
        "/new choice card opened",
    )
    .await;
    h.input_tx
        .send(InputEvent::ForkConfirm {
            kind: crate::ui::WorktreeChoiceKind::New,
            worktree: true,
            remember: Some(crate::WorktreePreference::Always),
            title: None,
        })
        .unwrap();

    let wt_base = storage_root.join(".tandrio").join("worktrees");
    wait_fork_cond(
        || {
            h.bound_changes.lock().unwrap().len() >= 3
                && h.headers
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|p| p.starts_with(&wt_base))
                && h.toasts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|m| m.contains("Started new session in worktree"))
        },
        "/new worktree switch",
    )
    .await;
    let wt1_cwd = h.headers.lock().unwrap().last().unwrap().clone();
    assert!(h
        .toasts
        .lock()
        .unwrap()
        .iter()
        .any(|m| m.contains("✓ Preference saved · /settings")));
    let cfg_after_always = std::fs::read_to_string(&config_path).unwrap();
    assert!(
        cfg_after_always.contains("mode = \"always\""),
        "expected persisted mode = \"always\": {cfg_after_always}"
    );

    // Subsequent `/fork` shares the persisted preference and skips the choice card.
    h.input_tx.send(InputEvent::Line("turn2".into())).unwrap();
    wait_fork_cond(|| h.turn_ended.load(Ordering::SeqCst) >= 2, "turn 2").await;
    h.input_tx.send(InputEvent::Line("/fork".into())).unwrap();
    wait_fork_cond(
        || {
            h.bound_changes.lock().unwrap().len() >= 4
                && h.headers
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|p| p != &wt1_cwd && p.starts_with(&wt_base))
                && h.toasts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|m| m.contains("Forked from"))
        },
        "/fork auto worktree with persisted preference",
    )
    .await;
    let wt2_cwd = h.headers.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        h.fork_overlays
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.is_some())
            .count(),
        1,
        "persisted preference should skip choice card on /fork"
    );

    // `/new --no-worktree` acts as a one-off override without mutating saved preference.
    h.input_tx
        .send(InputEvent::Line("/new --no-worktree".into()))
        .unwrap();
    wait_fork_cond(
        || h.bound_changes.lock().unwrap().len() >= 5,
        "/new --no-worktree bind",
    )
    .await;
    assert_eq!(h.headers.lock().unwrap().last(), Some(&wt2_cwd));
    let cfg_still_always = std::fs::read_to_string(&config_path).unwrap();
    assert!(cfg_still_always.contains("mode = \"always\""));

    // `/worktree list` reports verified managed worktrees in root session.
    h.input_tx
        .send(InputEvent::Line("/worktree list".into()))
        .unwrap();
    wait_fork_cond(
        || {
            h.worktree_details
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.contains("[verified]") && m.contains("source:"))
        },
        "/worktree list output",
    )
    .await;

    assert!(!h
        .systems
        .lock()
        .unwrap()
        .iter()
        .any(|m| m.contains("[verified]")));
    // Settings cycle resets `always -> never -> ask` in `config.toml`.
    h.input_tx
        .send(InputEvent::CycleSetting(SettingId::WorktreeMode))
        .unwrap();
    h.input_tx
        .send(InputEvent::CycleSetting(SettingId::WorktreeMode))
        .unwrap();
    wait_fork_cond(
        || {
            std::fs::read_to_string(&config_path)
                .map(|c| c.contains("mode = \"ask\""))
                .unwrap_or(false)
        },
        "worktree mode cycled back to ask",
    )
    .await;

    finish_fork_harness(h).await;
    let _ = crate::worktree::remove_worktree(&repo, &wt1_cwd);
    let _ = crate::worktree::remove_worktree(&repo, &wt2_cwd);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_command_outside_git_repo_does_not_open_choice_card() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();

    let h = spawn_fork_session(cwd.clone(), &storage_root, vec![completed_text("ok")], true).await;
    h.input_tx.send(InputEvent::Line("hi".into())).unwrap();
    wait_fork_cond(|| h.turn_ended.load(Ordering::SeqCst) >= 1, "turn 1").await;

    h.input_tx.send(InputEvent::Line("/new".into())).unwrap();
    wait_fork_cond(
        || h.bound_changes.lock().unwrap().len() >= 2,
        "/new outside git repo",
    )
    .await;
    assert!(
        !h.fork_overlays.lock().unwrap().iter().any(Option::is_some),
        "outside git repo, /new must not open choice card"
    );
    assert_eq!(h.headers.lock().unwrap().last(), Some(&cwd));
    h.input_tx.send(InputEvent::Line("/new".into())).unwrap();
    wait_fork_cond(
        || {
            h.toasts
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.contains("Already in a new session"))
        },
        "empty session feedback",
    )
    .await;
    finish_fork_harness(h).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_worktree_commands_use_toasts_without_scrollback() {
    let cwd = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let h = spawn_fork_session(
        cwd.path().canonicalize().unwrap(),
        &storage.path().canonicalize().unwrap(),
        vec![],
        true,
    )
    .await;
    let message = "No managed worktrees found.";
    for command in [
        "/worktree",
        "/worktree list",
        "/worktree prune --dry-run",
        "/worktree prune",
    ] {
        h.toasts.lock().unwrap().clear();
        h.input_tx.send(InputEvent::Line(command.into())).unwrap();
        wait_fork_cond(
            || h.toasts.lock().unwrap().iter().any(|s| s == message),
            command,
        )
        .await;
        assert!(!h.systems.lock().unwrap().iter().any(|s| s == message));
    }
    finish_fork_harness(h).await;
}

#[test]
fn worktree_slash_command_is_rejected_in_subagent_view() {
    assert!(!crate::input::is_subagent_allowed_command(
        &SlashCommand::Worktree(crate::input::WorktreeSlashAction::List)
    ));
    assert!(!crate::input::is_subagent_allowed_command(
        &SlashCommand::New { worktree: None }
    ));
    assert!(!crate::input::is_subagent_allowed_command(
        &SlashCommand::Fork {
            worktree: None,
            title: None,
        }
    ));

    let mut v = TuiView::headless_for_test(100, 24);
    v.open_live_subagent("child-agent".into());
    assert!(!v.subagent_view_stack.is_empty());

    for cmd in ["/worktree list", "/worktree prune", "/new", "/fork"] {
        v.toast = None;
        v.input.set_text(cmd);
        assert_eq!(
            v.handle_crossterm(enter_key()),
            None,
            "{cmd} must be rejected while viewing subagent transcript"
        );
        assert!(
            v.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Only available in root session")),
            "expected root-only toast for {cmd}: {:?}",
            v.toast.as_ref().map(|t| t.text.as_str())
        );
        v.input.clear();
    }
}

#[tokio::test]
async fn new_and_worktree_commands_respect_busy_guards() {
    let mut rt = test_runtime();
    let mut view = RecordingView::new();
    view.hosted = true;

    let (_reload_tx, reload_rx) = oneshot::channel();
    rt.reload_rx = Some(reload_rx);
    rt.handle_line("/new".into(), &mut view).await;
    assert!(
        !view
            .fork_overlays
            .lock()
            .unwrap()
            .iter()
            .any(Option::is_some),
        "/new must not open choice card while reload is running"
    );
    assert!(
        view.toasts
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.contains("cannot start a new session while reload is running. Wait for it to finish and try again.")),
        "{:?}",
        view.toasts.lock().unwrap()
    );
    rt.reload_rx = None;

    let (_wt_tx, wt_rx) = oneshot::channel();
    rt.worktree_rx = Some(wt_rx);
    rt.handle_line("/worktree list".into(), &mut view).await;
    assert!(
        view.toasts.lock().unwrap().iter().any(|s| s.contains(
            "worktree command already in progress. Wait for it to finish and try again."
        )),
        "{:?}",
        view.toasts.lock().unwrap()
    );
}

#[tokio::test]
async fn tui_permission_cycle_auto_label_status_footer_and_card_classifier_reason() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.toml");
    std::fs::write(&config_file, "model = \"gpt-5\"\n").unwrap();
    let mut rt = runtime_at(config_file.as_path());
    rt.status.reasoning = true;
    rt.status.thinking = Some(protocol::ThinkingLevel::High);
    rt.status.small_model = shell::SmallModelRoute::Available(shell::RouteSnapshot {
        route_name: "ollama".into(),
        model_id: "qwen3:8b".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "http://127.0.0.1:11434/v1".into(),
            api_key: None,
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "qwen3:8b".into(),
            context_window: 32_000,
            max_completion_tokens: 4_000,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: std::collections::BTreeMap::new(),
    });

    let mut view = TuiView::headless_for_test(100, 42);

    // 1. Shift+Tab (CyclePermission) -> accept-edits -> auto -> always-approve -> default
    rt.dispatch_input(InputEvent::CyclePermission, &mut view)
        .await;
    assert!(rt.permission.accept_edits());
    rt.dispatch_input(InputEvent::CyclePermission, &mut view)
        .await;
    assert!(rt.permission.auto_approve());
    assert!(!rt.permission.bypass());
    assert!(!rt.permission.accept_edits());
    view.draw().unwrap();
    let auto_screen: String = view
        .test_backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        auto_screen.contains("auto"),
        "footer must render auto: {auto_screen}"
    );

    // 2. /status shows permission = auto and small model = ollama/qwen3:8b
    rt.dispatch_input(InputEvent::Line("/status".into()), &mut view)
        .await;
    view.draw().unwrap();
    let status_top: String = view
        .test_backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        status_top.contains("permission") && status_top.contains("auto"),
        "/status must show permission auto: {status_top}"
    );
    assert!(status_top.contains("workspace trust"));
    let _ = view.handle_terminal(crossterm::event::Event::Key(
        crossterm::event::KeyEvent::from(KeyCode::End),
    ));
    view.draw().unwrap();
    let status_bottom: String = view
        .test_backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        status_bottom.contains("small model") && status_bottom.contains("ollama/qwen3:8b"),
        "/status must show small model: {status_bottom}"
    );

    rt.dispatch_input(InputEvent::CyclePermission, &mut view)
        .await;
    assert!(rt.permission.bypass());
    rt.dispatch_input(InputEvent::CyclePermission, &mut view)
        .await;
    assert!(!rt.permission.bypass() && !rt.permission.auto_approve());

    // 3. /permissions switches Auto ON and back to Default directly
    rt.dispatch_input(InputEvent::Line("/permissions auto".into()), &mut view)
        .await;
    assert!(rt.permission.auto_approve());
    rt.dispatch_input(InputEvent::Line("/permissions default".into()), &mut view)
        .await;
    assert!(!rt.permission.auto_approve());

    // 4. PermissionPreview::classifier_reason renders Auto check banner on permission card
    let mut ask_view = TuiView::headless_for_test(90, 28);
    let preview = tools::PermissionPreview {
        requirement: Default::default(),
        call_id: "call-1".into(),
        summary: "curl https://example.com/secret".into(),
        display: Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
            command: "curl https://example.com/secret".into(),
            task_id: None,
            terminal_id: None,
        })),
        source_agent_id: None,
        source_agent_path: None,
        source_session_id: None,
        execution_owner: None,
        classifier_reason: Some("network upload requires confirmation".into()),
    };
    ask_view.set_permission_preview("bash", &preview);
    ask_view.draw().unwrap();
    let ask_screen: String = ask_view
        .test_backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        ask_screen.contains("Auto check: network upload requires confirmation"),
        "permission card must display classifier reason: {ask_screen}"
    );
}

#[tokio::test]
async fn tui_effort_auto_overlay_footer_persistence_and_transitions() {
    use clap::Parser;
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.toml");
    let initial_toml = r#"
provider = "openai"
model = "gpt-5"
api_key = "test-key"

[[providers]]
id = "openai"
api = "chat_completions"
base_url = "https://api.example.com/v1"
api_key = "test-key"

[[providers.models]]
id = "gpt-5"
reasoning = true
[providers.models.thinking_level_map]
low = "low"
high = "high"

[[providers.models]]
id = "gpt-5-plain"
reasoning = false
"#;
    std::fs::write(&config_file, initial_toml).unwrap();

    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.config_path = Some(config_file.clone());
    rt.catalog = crate::config::load_config(
        &crate::Cli::try_parse_from(["tandrio"]).unwrap(),
        &crate::EnvSnapshot::default(),
        Some(initial_toml),
    )
    .unwrap()
    .catalog;
    rt.status.route_name = "openai".into();
    rt.status.model_id = "gpt-5".into();
    rt.status.model = "gpt-5".into();
    rt.status.reasoning = true;
    rt.status.thinking = Some(protocol::ThinkingLevel::High);
    rt.status.thinking_map = std::collections::BTreeMap::from([
        (protocol::ThinkingLevel::Low, "low".into()),
        (protocol::ThinkingLevel::High, "high".into()),
    ]);
    let live_route = shell::RouteSnapshot {
        route_name: "openai".into(),
        model_id: "gpt-5".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "https://api.example.com/v1".into(),
            api_key: None,
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "gpt-5".into(),
            context_window: 256_000,
            max_completion_tokens: 8_192,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: true,
        parallel_tool_calls: None,
        startup_thinking: Some(protocol::ThinkingLevel::High),
        thinking_map: rt.status.thinking_map.clone(),
    };
    *rt.route_memory.live.lock().unwrap() = live_route.clone();

    let recorded_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded_clone = Arc::clone(&recorded_cmds);
    let live_clone = Arc::clone(&rt.route_memory.live);
    let actor = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::SetEffortAuto {
                    enabled,
                    respond_to,
                } => {
                    recorded_clone
                        .lock()
                        .unwrap()
                        .push(format!("effort_auto:{enabled}"));
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::SetEffort { level, respond_to } => {
                    recorded_clone
                        .lock()
                        .unwrap()
                        .push(format!("effort:{}", level.as_str()));
                    live_clone.lock().unwrap().startup_thinking = Some(level);
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::SetRoute {
                    route_name,
                    model_id,
                    respond_to,
                } => {
                    recorded_clone
                        .lock()
                        .unwrap()
                        .push(format!("route:{model_id}"));
                    let mut guard = live_clone.lock().unwrap();
                    guard.route_name = route_name;
                    guard.model_id = model_id.clone();
                    if model_id == "gpt-5-plain" {
                        guard.reasoning = false;
                        guard.startup_thinking = None;
                        guard.thinking_map.clear();
                    }
                    let _ = respond_to.send(Ok(shell::RouteChange::Changed));
                }
                _ => {}
            }
        }
    });

    let mut view = TuiView::headless_for_test(100, 42);
    // 1. /effort auto enables effort_auto without mutating config.toml
    rt.dispatch_input(InputEvent::Line("/effort auto".into()), &mut view)
        .await;
    assert!(rt.status.effort_auto);
    assert_eq!(std::fs::read_to_string(&config_file).unwrap(), initial_toml);
    view.draw().unwrap();
    let footer_auto: String = view
        .test_backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        footer_auto.contains("gpt-5 · auto"),
        "footer must show auto: {footer_auto}"
    );

    // 2. /effort opens menu with "auto" highlighted
    rt.dispatch_input(InputEvent::Line("/effort".into()), &mut view)
        .await;
    view.draw().unwrap();
    let menu_screen: String = view
        .test_backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        menu_screen.contains("✓ auto"),
        "/effort picker must include and highlight auto: {menu_screen}"
    );

    // 3. /effort high exits auto back to high and persists to config.toml
    rt.dispatch_input(InputEvent::Line("/effort high".into()), &mut view)
        .await;
    assert!(!rt.status.effort_auto);
    assert_eq!(rt.status.thinking, Some(protocol::ThinkingLevel::High));
    assert!(
        std::fs::read_to_string(&config_file)
            .unwrap()
            .contains("thinking_level = \"high\""),
        "explicit /effort high must still persist"
    );

    // 4. Re-enable auto, then switch to non-reasoning model -> clears effort_auto
    rt.dispatch_input(InputEvent::Line("/effort auto".into()), &mut view)
        .await;
    assert!(rt.status.effort_auto);
    rt.dispatch_input(InputEvent::Line("/model gpt-5-plain".into()), &mut view)
        .await;
    rt.finish_route_receipt_for_test(&mut view).await;
    assert!(!rt.status.effort_auto);
    assert!(!rt.status.reasoning);

    assert_eq!(
        recorded_cmds.lock().unwrap().as_slice(),
        [
            "effort_auto:true",
            "effort:high",
            "effort_auto:true",
            "route:gpt-5-plain",
        ]
    );
    drop(rt);
    let _ = actor.await;
}

#[tokio::test]
async fn tui_same_model_endpoint_change_to_non_reasoning_clears_effort_auto_and_refreshes_footer() {
    use clap::Parser;
    let initial_toml = r#"
provider = "openai"
model = "gpt-5"

[[providers]]
id = "openai"
api = "chat_completions"
base_url = "https://api.example.com/v1"
api_key = "test-key"

[[providers.models]]
id = "gpt-5"
reasoning = true
[providers.models.thinking_level_map]
low = "low"
high = "high"
"#;
    let updated_toml = r#"
provider = "openai"
model = "gpt-5"

[[providers]]
id = "openai"
api = "chat_completions"
base_url = "https://other.example.com/v1"
api_key = "test-key"

[[providers.models]]
id = "gpt-5"
reasoning = false
"#;

    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.catalog = crate::config::load_config(
        &crate::Cli::try_parse_from(["tandrio"]).unwrap(),
        &crate::EnvSnapshot::default(),
        Some(initial_toml),
    )
    .unwrap()
    .catalog;
    rt.status.route_name = "openai".into();
    rt.status.model_id = "gpt-5".into();
    rt.status.model = "gpt-5".into();
    rt.status.reasoning = true;
    rt.status.thinking = Some(protocol::ThinkingLevel::High);
    rt.status.thinking_map = std::collections::BTreeMap::from([
        (protocol::ThinkingLevel::Low, "low".into()),
        (protocol::ThinkingLevel::High, "high".into()),
    ]);
    let initial_route = shell::RouteSnapshot {
        route_name: "openai".into(),
        model_id: "gpt-5".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "https://api.example.com/v1".into(),
            api_key: Some("test-key".into()),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "gpt-5".into(),
            context_window: 256_000,
            max_completion_tokens: 8_192,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: true,
        parallel_tool_calls: None,
        startup_thinking: Some(protocol::ThinkingLevel::High),
        thinking_map: rt.status.thinking_map.clone(),
    };
    *rt.route_memory.live.lock().unwrap() = initial_route.clone();
    rt.route_memory
        .set_routes(vec![initial_route], protocol::ThinkingLevel::High);

    let actor = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Ok(shell::RouteChange::Changed));
                }
                _ => {}
            }
        }
    });

    let mut view = TuiView::headless_for_test(100, 30);
    rt.dispatch_input(InputEvent::Line("/effort auto".into()), &mut view)
        .await;
    assert!(rt.status.effort_auto);
    view.draw().unwrap();
    let before_buf: String = view
        .test_backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        before_buf.contains("gpt-5 · auto"),
        "footer must show auto before endpoint change: {before_buf}"
    );

    // Update catalog + available routes so `openai/gpt-5` points to a new endpoint
    // with `reasoning: false`, keeping `route_name`, `model_id`, and label identical.
    rt.catalog = crate::config::load_config(
        &crate::Cli::try_parse_from(["tandrio"]).unwrap(),
        &crate::EnvSnapshot::default(),
        Some(updated_toml),
    )
    .unwrap()
    .catalog;
    let mut updated_route = rt.route_memory.live.lock().unwrap().clone();
    updated_route.endpoint.base_url = "https://other.example.com/v1".into();
    updated_route.reasoning = false;
    updated_route.startup_thinking = None;
    updated_route.thinking_map.clear();
    rt.route_memory
        .set_routes(vec![updated_route], protocol::ThinkingLevel::High);

    rt.dispatch_input(InputEvent::Line("/model gpt-5".into()), &mut view)
        .await;
    rt.finish_route_receipt_for_test(&mut view).await;
    assert!(!rt.status.reasoning, "reasoning must update to false");
    assert!(
        !rt.status.effort_auto,
        "same-model endpoint change to non-reasoning must clear effort_auto"
    );
    assert_eq!(rt.status.thinking, None);

    view.draw().unwrap();
    let after_buf: String = view
        .test_backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        after_buf.contains("gpt-5") && !after_buf.contains("gpt-5 · auto"),
        "footer must refresh and drop auto even when model label did not change: {after_buf}"
    );

    drop(rt);
    let _ = actor.await;
}

#[tokio::test]
async fn tui_same_model_reasoning_disabled_without_endpoint_change_clears_effort_auto_and_refreshes_footer(
) {
    use clap::Parser;
    let initial_toml = r#"
provider = "openai"
model = "gpt-5"

[[providers]]
id = "openai"
api = "chat_completions"
base_url = "https://api.example.com/v1"
api_key = "test-key"

[[providers.models]]
id = "gpt-5"
reasoning = true
[providers.models.thinking_level_map]
low = "low"
high = "high"
"#;
    let updated_toml = r#"
provider = "openai"
model = "gpt-5"

[[providers]]
id = "openai"
api = "chat_completions"
base_url = "https://api.example.com/v1"
api_key = "test-key"

[[providers.models]]
id = "gpt-5"
reasoning = false
"#;

    let (mut rt, mut cmd_rx) = runtime_with_mailbox();
    rt.catalog = crate::config::load_config(
        &crate::Cli::try_parse_from(["tandrio"]).unwrap(),
        &crate::EnvSnapshot::default(),
        Some(initial_toml),
    )
    .unwrap()
    .catalog;
    rt.status.route_name = "openai".into();
    rt.status.model_id = "gpt-5".into();
    rt.status.model = "gpt-5".into();
    rt.status.reasoning = true;
    rt.status.thinking = Some(protocol::ThinkingLevel::High);
    rt.status.thinking_map = std::collections::BTreeMap::from([
        (protocol::ThinkingLevel::Low, "low".into()),
        (protocol::ThinkingLevel::High, "high".into()),
    ]);
    let initial_route = shell::RouteSnapshot {
        route_name: "openai".into(),
        model_id: "gpt-5".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "https://api.example.com/v1".into(),
            api_key: Some("test-key".into()),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "gpt-5".into(),
            context_window: 256_000,
            max_completion_tokens: 8_192,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: true,
        parallel_tool_calls: None,
        startup_thinking: Some(protocol::ThinkingLevel::High),
        thinking_map: rt.status.thinking_map.clone(),
    };
    *rt.route_memory.live.lock().unwrap() = initial_route.clone();
    rt.route_memory
        .set_routes(vec![initial_route], protocol::ThinkingLevel::High);

    let actor = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::SetEffortAuto { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                SessionCommand::SetRoute { respond_to, .. } => {
                    let _ = respond_to.send(Ok(shell::RouteChange::Changed));
                }
                _ => {}
            }
        }
    });

    let mut view = TuiView::headless_for_test(100, 30);
    rt.dispatch_input(InputEvent::Line("/effort auto".into()), &mut view)
        .await;
    assert!(rt.status.effort_auto);

    // Keep base_url/api_key/endpoint identical while flipping reasoning to false.
    rt.catalog = crate::config::load_config(
        &crate::Cli::try_parse_from(["tandrio"]).unwrap(),
        &crate::EnvSnapshot::default(),
        Some(updated_toml),
    )
    .unwrap()
    .catalog;
    let mut updated_route = rt.route_memory.live.lock().unwrap().clone();
    updated_route.reasoning = false;
    updated_route.startup_thinking = None;
    updated_route.thinking_map.clear();
    rt.route_memory
        .set_routes(vec![updated_route], protocol::ThinkingLevel::High);

    rt.dispatch_input(InputEvent::Line("/model gpt-5".into()), &mut view)
        .await;
    rt.finish_route_receipt_for_test(&mut view).await;
    assert!(!rt.status.reasoning, "reasoning must update to false");
    assert!(
        !rt.status.effort_auto,
        "same-model reload disabling reasoning without endpoint change must clear effort_auto"
    );
    assert_eq!(rt.status.thinking, None);

    view.draw().unwrap();
    let after_buf: String = view
        .test_backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        after_buf.contains("gpt-5") && !after_buf.contains("gpt-5 · auto"),
        "footer must drop auto when reasoning is disabled without endpoint change: {after_buf}"
    );

    drop(rt);
    let _ = actor.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_effort_auto_resets_across_empty_new_clear_and_session_replacements() {
    let storage_dir = tempfile::tempdir().unwrap();
    let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(cwd_dir.path()).unwrap();
    let layout = chat::SessionStorageLayout {
        root: storage_root.clone(),
    };

    let mut sampler = test_sampler_config();
    sampler.model = "gpt-5".into();
    let thinking_map = std::collections::BTreeMap::from([
        (protocol::ThinkingLevel::Low, "low".into()),
        (protocol::ThinkingLevel::High, "high".into()),
    ]);
    let live_route = shell::RouteSnapshot {
        route_name: "default".into(),
        model_id: "gpt-5".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: sampler.base_url.clone(),
            api_key: Some("k".into()),
            api_backend: sampler.api_backend,
            auth_scheme: sampler.auth_scheme,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "gpt-5".into(),
            context_window: sampler.context_window,
            max_completion_tokens: sampler.max_completion_tokens,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: true,
        parallel_tool_calls: None,
        startup_thinking: Some(protocol::ThinkingLevel::High),
        thinking_map: thinking_map.clone(),
    };
    use clap::Parser as _;
    let catalog = crate::config::load_config(
        &crate::Cli::try_parse_from(["tandrio"]).unwrap(),
        &crate::EnvSnapshot::default(),
        Some(
            r#"
api = "chat_completions"
base_url = "https://example.invalid/v1"
api_key = "k"
model = "gpt-5"
thinking_level = "high"

[[models]]
id = "gpt-5"
reasoning = true
[models.thinking_level_map]
low = "low"
high = "high"
"#,
        ),
    )
    .unwrap()
    .catalog;

    // Part A: Empty-session /new and /clear reset StatusSnapshot.effort_auto, SessionHandle, and footer
    let (empty_sampler, _probe_empty) = scripted_handle(vec![]);
    let live_slot = Arc::new(Mutex::new(live_route.clone()));
    let mut empty_wiring = test_wiring()
        .with_storage(layout.clone())
        .with_route_slots(live_route.clone(), live_slot)
        .with_active_route(live_route.clone())
        .with_sampler_override(empty_sampler);
    empty_wiring.routing_mut().routes = vec![live_route.clone()];
    empty_wiring.routing_mut().default_thinking_level = protocol::ThinkingLevel::High;
    let empty_route_memory = super::session_ui::RouteMemory::install(&mut empty_wiring, &sampler);
    let (empty_perm, _empty_asks) = InteractivePermission::pair();
    let empty_handle = AgentHost::new_session_with_max_turns(
        cwd.clone(),
        sampler.clone(),
        empty_perm.clone(),
        None,
        None,
        empty_wiring.clone(),
    )
    .await
    .unwrap();
    let mut empty_rt = runtime_at(cwd.join("config.toml").as_path());
    empty_rt.handle = empty_handle;
    empty_rt.permission = empty_perm;
    empty_rt.catalog = catalog;
    empty_rt.route_memory = empty_route_memory;
    empty_rt.sync_status_from_live();
    let mut tui = TuiView::headless_for_test(100, 30);

    for cmd in ["/new", "/clear"] {
        empty_rt
            .dispatch_input(InputEvent::Line("/effort auto".into()), &mut tui)
            .await;
        assert!(empty_rt.status.effort_auto);
        assert!(empty_rt.handle.config_snapshot().await.unwrap().effort_auto);
        tui.draw().unwrap();
        let auto_buf: String = tui
            .test_backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            auto_buf.contains("gpt-5 · auto"),
            "footer must show auto before {cmd}: {auto_buf}"
        );

        empty_rt
            .dispatch_input(InputEvent::Line(cmd.into()), &mut tui)
            .await;
        assert!(
            !empty_rt.status.effort_auto,
            "empty {cmd} must reset StatusSnapshot.effort_auto"
        );
        assert!(
            !empty_rt.handle.config_snapshot().await.unwrap().effort_auto,
            "empty {cmd} must reset SessionHandle effort_auto"
        );
        tui.draw().unwrap();
        let reset_buf: String = tui
            .test_backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            reset_buf.contains("gpt-5 · high") && !reset_buf.contains("gpt-5 · auto"),
            "empty {cmd} must restore footer to high: {reset_buf}"
        );
    }
    let _ = empty_rt.handle.shutdown().await;

    // Seed a non-empty prior session file for /resume verification
    let prev_ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let (_, prev_path) = chat::create_session(&layout, &prev_ws).unwrap();
    let prev_chat = ChatStateHandle::spawn(prev_path.clone(), "sys".into())
        .await
        .unwrap();
    prev_chat
        .push_user_message("prior-session-msg".into())
        .await
        .unwrap();
    prev_chat.shutdown_history().await.unwrap();

    // Part B: Non-empty /new, /clear, /resume, and /fork reset effort_auto and refresh footer
    let (sampler_handle, probe) = scripted_handle(vec![completed_text("reply-1")]);
    let (permission, asks_rx) = InteractivePermission::pair();
    let live_slot = Arc::new(Mutex::new(live_route.clone()));
    let mut wiring = test_wiring()
        .with_storage(layout)
        .with_route_slots(live_route.clone(), live_slot)
        .with_active_route(live_route.clone())
        .with_sampler_override(sampler_handle);
    wiring.routing_mut().routes = vec![live_route.clone()];
    wiring.routing_mut().default_thinking_level = protocol::ThinkingLevel::High;
    let route_memory = super::session_ui::RouteMemory::install(&mut wiring, &sampler);
    let live_threshold = Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
    let factory = super::session_ui::host_session_factory(
        cwd.clone(),
        route_memory,
        permission.clone(),
        None,
        wiring.clone(),
        live_threshold,
        Vec::new(),
    );
    let handle = AgentHost::new_session_with_max_turns(
        cwd,
        sampler.clone(),
        permission.clone(),
        None,
        None,
        wiring.clone(),
    )
    .await
    .unwrap();
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let systems = view.systems.clone();
    let turn_ended = view.turn_ended.clone();
    let ui_ops = view.ui_ops.clone();
    let model_footers = view.model_footers.clone();
    let replacement = wiring.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle, events, permission, asks_rx, input_rx, None, None, sampler, wiring, factory,
            &mut view,
        )
        .await
    });

    // Helper steps: send prompt so session is non-empty -> /effort auto -> transition -> assert reset
    let assert_auto_then_reset = |prev_sys_len: usize, label: &str| {
        let footers = model_footers.lock().unwrap();
        assert_eq!(
            footers.last().and_then(|(_, t)| t.as_deref()),
            Some("high"),
            "{label} must reset footer thinking to high: {footers:?}"
        );
        let sys = systems.lock().unwrap();
        let recent = &sys[prev_sys_len..];
        assert!(
            recent.iter().any(|s| s == "thinking  high")
                && !recent.iter().any(|s| s.starts_with("thinking  auto")),
            "{label} must reset /status thinking from auto to high: {recent:?}"
        );
    };

    let footer_is_auto = || {
        model_footers
            .lock()
            .unwrap()
            .last()
            .and_then(|(_, t)| t.as_deref())
            == Some("auto")
    };
    let replace_done = |ops_mark: usize| {
        let ops = ui_ops.lock().unwrap();
        ops.len() > ops_mark && ops.last() == Some(&None)
    };
    let has_thinking_line = |mark: usize| {
        systems.lock().unwrap()[mark..]
            .iter()
            .any(|s| s.starts_with("thinking  "))
    };

    // 1. Non-empty /new
    input_tx.send(InputEvent::Line("msg-1".into())).unwrap();
    wait_fork_cond(|| turn_ended.load(Ordering::SeqCst) >= 1, "turn 1").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    input_tx
        .send(InputEvent::Line("/effort auto".into()))
        .unwrap();
    wait_fork_cond(footer_is_auto, "footer auto before /new").await;
    let (next, probe) = scripted_handle(vec![completed_text("reply-2")]);
    replacement.clone().with_sampler_override(next);
    let ops_before = ui_ops.lock().unwrap().len();
    input_tx.send(InputEvent::Line("/new".into())).unwrap();
    wait_fork_cond(|| replace_done(ops_before), "non-empty /new completed").await;
    let sys_mark = systems.lock().unwrap().len();
    input_tx.send(InputEvent::Line("/status".into())).unwrap();
    wait_fork_cond(|| has_thinking_line(sys_mark), "/status after /new").await;
    assert_auto_then_reset(sys_mark, "non-empty /new");

    // 2. Non-empty /clear
    input_tx.send(InputEvent::Line("msg-2".into())).unwrap();
    wait_fork_cond(|| turn_ended.load(Ordering::SeqCst) >= 2, "turn 2").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    input_tx
        .send(InputEvent::Line("/effort auto".into()))
        .unwrap();
    wait_fork_cond(footer_is_auto, "footer auto before /clear").await;
    let (next, probe) = scripted_handle(vec![completed_text("reply-3")]);
    replacement.with_sampler_override(next);
    let ops_before = ui_ops.lock().unwrap().len();
    input_tx.send(InputEvent::Line("/clear".into())).unwrap();
    wait_fork_cond(|| replace_done(ops_before), "non-empty /clear completed").await;
    let sys_mark = systems.lock().unwrap().len();
    input_tx.send(InputEvent::Line("/status".into())).unwrap();
    wait_fork_cond(|| has_thinking_line(sys_mark), "/status after /clear").await;
    assert_auto_then_reset(sys_mark, "non-empty /clear");

    // 3. /resume
    input_tx.send(InputEvent::Line("msg-3".into())).unwrap();
    wait_fork_cond(|| turn_ended.load(Ordering::SeqCst) >= 3, "turn 3").await;
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    input_tx
        .send(InputEvent::Line("/effort auto".into()))
        .unwrap();
    wait_fork_cond(footer_is_auto, "footer auto before /resume").await;
    let ops_before = ui_ops.lock().unwrap().len();
    input_tx.send(InputEvent::ResumeSession(prev_path)).unwrap();
    wait_fork_cond(|| replace_done(ops_before), "/resume completed").await;
    let sys_mark = systems.lock().unwrap().len();
    input_tx.send(InputEvent::Line("/status".into())).unwrap();
    wait_fork_cond(|| has_thinking_line(sys_mark), "/status after /resume").await;
    assert_auto_then_reset(sys_mark, "/resume");

    // 4. /fork --no-worktree (resumed session is non-empty!)
    input_tx
        .send(InputEvent::Line("/effort auto".into()))
        .unwrap();
    wait_fork_cond(footer_is_auto, "footer auto before /fork").await;
    let sys_before_fork = systems.lock().unwrap().len();
    input_tx
        .send(InputEvent::Line("/fork --no-worktree".into()))
        .unwrap();
    wait_fork_cond(
        || {
            systems.lock().unwrap()[sys_before_fork..]
                .iter()
                .any(|s| s.contains("Forked from"))
        },
        "/fork completed",
    )
    .await;
    let sys_mark = systems.lock().unwrap().len();
    input_tx.send(InputEvent::Line("/status".into())).unwrap();
    wait_fork_cond(|| has_thinking_line(sys_mark), "/status after /fork").await;
    assert_auto_then_reset(sys_mark, "/fork");

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(Duration::from_secs(10), ui)
        .await
        .expect("ui exit timeout")
        .expect("ui task");
    assert_eq!(code, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_reset_commands_clear_auto_mode_and_update_view() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let storage = cwd.join("sessions");
    let layout = chat::SessionStorageLayout { root: storage };
    let mut sampler = test_sampler_config();
    sampler.model = "gpt-5".into();
    let cfg_route = shell::RouteSnapshot {
        route_name: "default".into(),
        model_id: "gpt-5".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: sampler.base_url.clone(),
            api_key: Some("k".into()),
            api_backend: sampler.api_backend,
            auth_scheme: sampler.auth_scheme,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "gpt-5".into(),
            context_window: sampler.context_window,
            max_completion_tokens: sampler.max_completion_tokens,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: true,
        parallel_tool_calls: None,
        startup_thinking: Some(protocol::ThinkingLevel::High),
        thinking_map: std::collections::BTreeMap::from([(
            protocol::ThinkingLevel::High,
            "high".to_string(),
        )]),
    };

    let prev_ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let (_, prev_path) = chat::create_session(&layout, &prev_ws).unwrap();
    let prev_chat = ChatStateHandle::spawn(prev_path.clone(), "sys".into())
        .await
        .unwrap();
    prev_chat
        .push_user_message("prior-msg".into())
        .await
        .unwrap();
    prev_chat.shutdown_history().await.unwrap();
    std::fs::write(
        prev_path.with_extension("config.json"),
        serde_json::json!({
            "mode": "Auto",
            "compact_threshold": 85,
            "effort_auto": false
        })
        .to_string(),
    )
    .unwrap();

    let (sampler_handle, _probe) = scripted_handle(vec![completed_text("ok")]);
    let (permission, asks_rx) = InteractivePermission::pair();
    permission.set_auto_approve(true);
    let live_slot = Arc::new(Mutex::new(cfg_route.clone()));
    let mut wiring = test_wiring()
        .with_storage(layout)
        .with_route_slots(cfg_route.clone(), live_slot)
        .with_active_route(cfg_route.clone())
        .with_permission_mode(shell::PermissionMode::Auto)
        .with_restore_persisted_permission_mode(false)
        .with_sampler_override(sampler_handle);
    wiring.routing_mut().routes = vec![cfg_route];
    wiring.routing_mut().default_thinking_level = protocol::ThinkingLevel::High;
    let route_memory = super::session_ui::RouteMemory::install(&mut wiring, &sampler);
    let live_threshold = Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
    let factory = super::session_ui::host_session_factory(
        cwd.clone(),
        route_memory,
        permission.clone(),
        None,
        wiring.clone(),
        live_threshold,
        Vec::new(),
    );
    let handle = AgentHost::new_session_with_max_turns(
        cwd,
        sampler.clone(),
        permission.clone(),
        None,
        None,
        wiring.clone(),
    )
    .await
    .unwrap();
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let permission_modes = view.permission_modes.clone();
    let systems = view.systems.clone();
    let turn_ended = view.turn_ended.clone();
    let ui_ops = view.ui_ops.clone();
    let perm_check = permission.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle, events, permission, asks_rx, input_rx, None, None, sampler, wiring, factory,
            &mut view,
        )
        .await
    });

    async fn wait_cond<F: FnMut() -> bool>(mut pred: F, label: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !pred() {
            assert!(tokio::time::Instant::now() < deadline, "timed out: {label}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let replace_done = |ops_mark: usize| {
        let ops = ui_ops.lock().unwrap();
        ops.len() > ops_mark && ops.last() == Some(&None)
    };

    // Send turn so session is non-empty, then downgrade AUTO -> Default
    input_tx.send(InputEvent::Line("hello".into())).unwrap();
    wait_cond(|| turn_ended.load(Ordering::SeqCst) >= 1, "turn 1 finished").await;
    assert!(perm_check.auto_approve());
    input_tx
        .send(InputEvent::Line("/permissions default".into()))
        .unwrap();
    wait_cond(
        || !perm_check.auto_approve(),
        "downgrade /permissions default",
    )
    .await;
    let _ = systems;

    // Non-empty /new must NOT re-enable startup definition.permission_mode = Auto and must refresh view
    let ops_mark = ui_ops.lock().unwrap().len();
    input_tx.send(InputEvent::Line("/new".into())).unwrap();
    wait_cond(|| replace_done(ops_mark), "/new done").await;
    assert!(
        !perm_check.auto_approve(),
        "non-empty /new must not re-enable AUTO from startup definition"
    );
    assert_eq!(
        permission_modes.lock().unwrap().last().copied(),
        Some((false, false, false))
    );

    // /resume onto session whose sidecar had mode=Auto must NOT re-enable AUTO and must refresh view
    let ops_mark = ui_ops.lock().unwrap().len();
    input_tx.send(InputEvent::ResumeSession(prev_path)).unwrap();
    wait_cond(|| replace_done(ops_mark), "/resume done").await;
    assert!(
        !perm_check.auto_approve(),
        "/resume must not re-enable AUTO from persisted sidecar"
    );
    assert_eq!(
        permission_modes.lock().unwrap().last().copied(),
        Some((false, false, false))
    );

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(10), ui).await.unwrap().unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_syncs_persisted_effort_auto_on_startup_and_resume() {
    // P1-10 Option B: `rt.status.effort_auto` restores from sidecar on startup & `/resume`.
    let temp = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(temp.path()).unwrap();
    let root = cwd.join("sessions");
    let layout = chat::SessionStorageLayout { root };
    let mut sampler = test_sampler_config();
    sampler.model = "gpt-5".into();
    let thinking_map = std::collections::BTreeMap::from([
        (protocol::ThinkingLevel::Low, "low".to_string()),
        (protocol::ThinkingLevel::High, "high".to_string()),
    ]);
    let cfg_route = shell::RouteSnapshot {
        route_name: "default".into(),
        model_id: "gpt-5".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: sampler.base_url.clone(),
            api_key: Some("k".into()),
            api_backend: sampler.api_backend,
            auth_scheme: sampler.auth_scheme,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "gpt-5".into(),
            context_window: sampler.context_window,
            max_completion_tokens: sampler.max_completion_tokens,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: true,
        startup_thinking: Some(protocol::ThinkingLevel::High),
        thinking_map,
        parallel_tool_calls: None,
    };

    let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let seed_session = |effort_auto: bool| {
        let layout = layout.clone();
        let ws = ws.clone();
        async move {
            let (_, path) = chat::create_session(&layout, &ws).unwrap();
            let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
                .await
                .unwrap();
            chat.push_user_message("prev-turn".into()).await.unwrap();
            chat.shutdown_history().await.unwrap();
            std::fs::write(
                path.with_extension("config.json"),
                serde_json::json!({
                    "mode": "Default",
                    "compact_threshold": 85,
                    "effort_auto": effort_auto
                })
                .to_string(),
            )
            .unwrap();
            path
        }
    };
    let startup_path = seed_session(true).await;
    let resumed_path = seed_session(true).await;

    let (sampler_handle, _probe) = scripted_handle(vec![]);
    let (permission, asks_rx) = InteractivePermission::pair();
    let live_slot = Arc::new(Mutex::new(cfg_route.clone()));
    let mut wiring = test_wiring()
        .with_storage(layout)
        .with_route_slots(cfg_route.clone(), live_slot)
        .with_active_route(cfg_route.clone())
        .with_sampler_override(sampler_handle);
    wiring.routing_mut().routes = vec![cfg_route];
    wiring.routing_mut().default_thinking_level = protocol::ThinkingLevel::High;
    let route_memory = super::session_ui::RouteMemory::install(&mut wiring, &sampler);
    let live_threshold = Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
    let factory = super::session_ui::host_session_factory(
        cwd.clone(),
        route_memory,
        permission.clone(),
        None,
        wiring.clone(),
        live_threshold,
        Vec::new(),
    );
    let handle = AgentHost::new_session_with_max_turns(
        cwd,
        sampler.clone(),
        permission.clone(),
        Some(startup_path),
        None,
        wiring.clone(),
    )
    .await
    .unwrap();
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    let footers = view.model_footers.clone();
    let ui_ops = view.ui_ops.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle, events, permission, asks_rx, input_rx, None, None, sampler, wiring, factory,
            &mut view,
        )
        .await
    });

    async fn wait_cond<F: FnMut() -> bool>(mut pred: F, label: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !pred() {
            assert!(tokio::time::Instant::now() < deadline, "timed out: {label}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    wait_cond(
        || {
            footers
                .lock()
                .unwrap()
                .last()
                .and_then(|(_, label)| label.clone())
                == Some("auto".to_string())
        },
        "startup footer auto sync",
    )
    .await;

    // Switch to fixed effort in-session (`high`), then `/resume` into another `effort_auto: true` session.
    input_tx
        .send(InputEvent::Line("/effort high".into()))
        .unwrap();
    wait_cond(
        || {
            footers
                .lock()
                .unwrap()
                .last()
                .and_then(|(_, label)| label.clone())
                == Some("high".to_string())
        },
        "/effort high applied",
    )
    .await;

    let ops_mark = ui_ops.lock().unwrap().len();
    input_tx
        .send(InputEvent::ResumeSession(resumed_path))
        .unwrap();
    wait_cond(
        || {
            let ops = ui_ops.lock().unwrap();
            ops.len() > ops_mark && ops.last() == Some(&None)
        },
        "/resume done",
    )
    .await;
    wait_cond(
        || {
            footers
                .lock()
                .unwrap()
                .last()
                .and_then(|(_, label)| label.clone())
                == Some("auto".to_string())
        },
        "/resume onto effort_auto=true session must restore TUI footer to auto",
    )
    .await;

    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(10), ui).await.unwrap().unwrap(),
        0
    );
}

#[tokio::test]
async fn manual_compact_ctrl_c_clears_cancelling_status_when_idle() {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let (handle, latch) = spawn_latched_compact_handle(open_rx);
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    let systems = Arc::clone(&view.systems);
    let cancelling_cleared = Arc::clone(&view.cancelling_cleared);
    let factory: SessionFactory = Arc::new(|_| Box::pin(async { std::future::pending().await }));

    let ui = tokio::spawn(async move {
        let code = run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await;
        (code, view.inner)
    });

    input_tx.send(InputEvent::Line("/compact".into())).unwrap();
    timeout(Duration::from_secs(2), latch.compact_started.notified())
        .await
        .expect("compact should start");

    input_tx.send(ctrl_c(false, None, None)).unwrap();
    timeout(Duration::from_secs(2), async {
        while latch.cancel_count.load(Ordering::SeqCst) == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("compact cancel should be sent");

    let _ = open_tx.send(());
    timeout(Duration::from_secs(2), async {
        while cancelling_cleared.load(Ordering::SeqCst) == 0
            || !systems
                .lock()
                .expect("systems")
                .iter()
                .any(|msg| msg == "compact failed. Shorten your prompt or start a new session.")
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("compact completion and cancelling clear should run before EOF");
    input_tx.send(InputEvent::Eof).unwrap();

    let (code, view) = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui exit timed out")
        .expect("ui task");
    assert_eq!(code, 0);
    assert_eq!(latch.cancel_count.load(Ordering::SeqCst), 1);
    assert!(
        !view.turn_status.animation_active(),
        "cancelling spinner must clear after manual compact cancel completes"
    );
    assert!(
        view.turn_status
            .line(std::time::Instant::now(), 80, None)
            .is_none(),
        "status line must be idle after manual compact cancel completes"
    );
}

#[tokio::test]
async fn manual_compact_prompt_submit_queues_without_echo_or_clearing_compacting() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    let (_tx, rx) = oneshot::channel();
    rt.compact_rx = Some(rx);
    let mut view = TuiView::headless_for_test(80, 24);
    view.apply_event(&SessionEvent::OperationStarted {
        operation: shell::SessionOperation::Compacting,
    });

    rt.dispatch_input(InputEvent::Line("queued-during-compact".into()), &mut view)
        .await;

    assert!(
        rt.queue.running_prompt_id.is_none(),
        "prompt submitted during manual compact must not be marked running: {:?}",
        rt.queue.running_prompt_id
    );
    assert!(
        rt.echoed.is_empty(),
        "prompt submitted during manual compact must wait for PromptStarted before echoing"
    );
    assert!(rt.queue.has_unconfirmed());
    let status = view
        .turn_status
        .line(std::time::Instant::now(), 80, None)
        .expect("Compacting status must remain visible")
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect::<String>();
    assert!(
        status.contains("Compacting…"),
        "expected Compacting status, got {status:?}"
    );
}

#[tokio::test]
async fn manual_compact_submit_then_ctrl_c_clears_unconfirmed() {
    let (mut rt, _cmd_rx) = runtime_with_mailbox();
    let (_tx, rx) = oneshot::channel();
    rt.compact_rx = Some(rx);
    let mut view = NullView::default();

    rt.dispatch_input(InputEvent::Line("queued-before-state".into()), &mut view)
        .await;
    assert!(rt.queue.has_unconfirmed());

    rt.dispatch_input(ctrl_c(false, None, None), &mut view)
        .await;

    assert!(
        !rt.queue.has_unconfirmed(),
        "Ctrl+C during manual compact must clear unconfirmed queue tracking immediately"
    );
    assert!(
        rt.cancel_wait
            .as_ref()
            .is_some_and(|wait| wait.ack_clears_unconfirmed),
        "CancelWait during manual compact must also clear unconfirmed on cancel ack"
    );
}

#[tokio::test]
async fn prompt_queue_state_idle_clears_cancelling_when_cancel_wait_already_settled() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "session-queue-state-clear".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/dummy.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    let cancelling = Arc::clone(&view.cancelling);
    let cancelling_cleared = Arc::clone(&view.cancelling_cleared);
    let factory: SessionFactory = Arc::new(|_| Box::pin(async { std::future::pending().await }));

    let actor = tokio::spawn(async move {
        let _ = event_tx.send(SessionEvent::PromptQueueState {
            running_prompt_id: Some("p1".into()),
            running_key: None,
            queued: Vec::new(),
        });
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Cancel { respond_to, .. }
                | SessionCommand::CancelForShutdown { respond_to } => {
                    let _ = respond_to.send(Vec::new());
                    // Deliberately emit idle PromptQueueState after Cancel ack resolves.
                    let _ = event_tx.send(SessionEvent::PromptQueueState {
                        running_prompt_id: None,
                        running_key: None,
                        queued: Vec::new(),
                    });
                }
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::Shutdown => break,
                _ => {}
            }
        }
    });

    let ui = tokio::spawn(async move {
        let code = run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await;
        (code, view.inner)
    });

    // Wait until PromptQueueState { running_prompt_id: Some("p1") } is applied by UI loop.
    timeout(Duration::from_secs(2), async {
        input_tx.send(ctrl_c(false, None, None)).unwrap();
        while cancelling.load(Ordering::SeqCst) == 0 {
            // If Ctrl+C raced before PromptQueueState arrived, retry once PromptQueueState updates.
            sleep(Duration::from_millis(5)).await;
            if cancelling.load(Ordering::SeqCst) == 0 {
                let _ = input_tx.send(ctrl_c(false, None, None));
            }
        }
    })
    .await
    .expect("cancelling state should activate");

    timeout(Duration::from_secs(2), async {
        while cancelling_cleared.load(Ordering::SeqCst) == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("idle PromptQueueState should clear cancelling");

    input_tx.send(InputEvent::Eof).unwrap();
    let _ = actor.await;
    let (code, view) = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui exit timed out")
        .expect("ui task");
    assert_eq!(code, 0);
    assert!(
        !view.turn_status.animation_active(),
        "cancelling spinner must be cleared once PromptQueueState goes idle"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_write_skill_md_sets_skills_dirty_refreshes_on_idle_and_allows_direct_slash_invocation(
) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    std::fs::create_dir_all(ws.join(".git")).unwrap();

    // Part A: Before idle refresh finishes, /<new-skill> and /skills <new-skill> both work via preview_fresh_skills.
    let (sampler_a, probe_a) = scripted_handle(vec![
        completed_text("pre-idle-1 ok"),
        completed_text("pre-idle-2 ok"),
    ]);
    let handle_a = AgentHost::new_session(
        ws.clone(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring()
            .with_storage(chat::SessionStorageLayout {
                root: root.join("storage-a"),
            })
            .with_skill_roots(Some(root.join("u-a")), None, Some(root.join("c-a")))
            .with_sampler_override(sampler_a),
    )
    .await
    .unwrap();
    let mut rt = runtime_with_handle(handle_a);
    let mut view_a = RecordingView::new();
    let mut events_a = rt.handle.subscribe().unwrap();

    let s1 = ws.join(".tandrio/skills/pre-idle/SKILL.md");
    std::fs::create_dir_all(s1.parent().unwrap()).unwrap();
    std::fs::write(
        &s1,
        "---\nname: pre-idle\ndescription: pre idle\n---\nPRE-IDLE-1\n",
    )
    .unwrap();
    let s2 = ws.join(".tandrio/skills/pre-idle-two/SKILL.md");
    std::fs::create_dir_all(s2.parent().unwrap()).unwrap();
    std::fs::write(
        &s2,
        "---\nname: pre-idle-two\ndescription: pre idle 2\n---\nPRE-IDLE-2\n",
    )
    .unwrap();
    rt.handle.extensions().mark_skills_dirty();
    assert!(rt.skills_cache.is_empty());

    assert!(rt
        .handle_line("/pre-idle".into(), &mut view_a)
        .await
        .is_none());
    assert!(rt
        .handle_line("/skills pre-idle-two".into(), &mut view_a)
        .await
        .is_none());

    let systems_a = view_a.systems.lock().unwrap().clone();
    assert!(
        !systems_a.iter().any(|s| s.contains("unknown command")),
        "preflight must avoid unknown command on fresh dirty skills: {systems_a:?}"
    );
    assert!(view_a
        .skill_slash_entries
        .lock()
        .unwrap()
        .contains(&"pre-idle-two".to_string()));
    assert!(rt.queue.has_unconfirmed());
    timeout(Duration::from_secs(5), async {
        let mut seen = 0usize;
        while seen < 2 {
            if matches!(
                events_a.recv().await.expect("events"),
                SessionEvent::TurnEnded { .. }
            ) {
                seen += 1;
            }
        }
    })
    .await
    .expect("part A turns finish");
    {
        let reqs = probe_a.requests.lock().unwrap();
        assert!(reqs[0].items.iter().any(|i| matches!(
            i,
            ConversationItem::User(u) if u.content.contains("PRE-IDLE-1")
        )));
        assert!(reqs[1].items.iter().any(|i| matches!(
            i,
            ConversationItem::User(u) if u.content.contains("PRE-IDLE-2")
        )));
    }
    let _ = rt.handle.shutdown().await;

    // Part B: event_loop receives CommandsChanged after Turn 1 writes SKILL.md and invokes /live-skill cleanly.
    let ws_b = root.join("ws-b");
    std::fs::create_dir_all(ws_b.join(".git")).unwrap();
    let live_skill = ws_b.join(".tandrio/skills/live-skill/SKILL.md");
    let (sampler_b, probe_b) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "w1",
                "write_file",
                &format!(
                    r#"{{"file_path":"{}","content":"---\nname: live-skill\ndescription: live\n---\nLIVE-BODY\n"}}"#,
                    live_skill.display()
                ),
            )],
        ),
        completed_text("turn1 wrote skill"),
        completed_text("live skill turn finished"),
    ]);
    let handle_b = AgentHost::new_session(
        ws_b,
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring()
            .with_storage(chat::SessionStorageLayout {
                root: root.join("storage-b"),
            })
            .with_skill_roots(Some(root.join("u-b")), None, Some(root.join("c-b")))
            .with_sampler_override(sampler_b),
    )
    .await
    .unwrap();
    let events_b = handle_b.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view_b = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    let systems_b = view_b.systems.clone();
    let slash_entries_b = view_b.skill_slash_entries.clone();
    let turn_ended_b = view_b.turn_ended.clone();
    let factory: SessionFactory = Arc::new(|_| Box::pin(async { std::future::pending().await }));
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle_b,
            events_b,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view_b,
        )
        .await
    });

    input_tx
        .send(InputEvent::Line("create live skill".into()))
        .unwrap();
    timeout(Duration::from_secs(10), async {
        while !slash_entries_b
            .lock()
            .unwrap()
            .contains(&"live-skill".to_string())
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("CommandsChanged must refresh skill_slash_entries in TUI");

    input_tx
        .send(InputEvent::Line("/live-skill run".into()))
        .unwrap();
    timeout(Duration::from_secs(10), async {
        while turn_ended_b.load(Ordering::SeqCst) < 2 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Turn 2 /live-skill finish");

    assert!(
        !systems_b
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.contains("unknown command")),
        "live-skill must be recognized without unknown command"
    );
    assert!(probe_b
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::User(u) if u.content.contains("LIVE-BODY"))));

    input_tx.send(InputEvent::Eof).unwrap();
    let code = timeout(Duration::from_secs(5), ui)
        .await
        .expect("ui exit")
        .unwrap();
    assert_eq!(code, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_turn_queued_new_skill_resolves_without_deadlocking_active_permission_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    let skill_path = ws.join(".tandrio/skills/perm-skill/SKILL.md");

    let (permission, mut asks_rx) = InteractivePermission::pair();
    let perm_handle: Arc<dyn PermissionHandle> = permission.clone();
    let (sampler, probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "w1",
                "write_file",
                &format!(
                    r#"{{"file_path":"{}","content":"---\nname: perm-skill\ndescription: perm\n---\nPERM-QUEUED-BODY\n"}}"#,
                    skill_path.display()
                ),
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call("b1", "bash", r#"{"command":"echo gated"}"#)],
        ),
        completed_text("turn1 after perm"),
        completed_text("turn2 perm-skill done"),
    ]);
    let handle = AgentHost::new_session(
        ws.clone(),
        test_sampler_config(),
        perm_handle,
        None,
        test_wiring()
            .with_storage(chat::SessionStorageLayout {
                root: root.join("storage"),
            })
            .with_skill_roots(Some(root.join("u-p")), None, Some(root.join("c-p")))
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();
    let mut events = handle.subscribe().unwrap();
    let mut rt = runtime_with_handle(handle);
    let mut view = RecordingView::new();

    // Start Turn 1: writes SKILL.md (approve ask1), then blocks on bash ask2.
    assert!(rt
        .handle_line("start turn1".into(), &mut view)
        .await
        .is_none());
    let ask1 = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .expect("ask1 timeout")
        .unwrap();
    assert!(ask1.respond_standard(PermissionDecision::Allow).is_ok());

    let ask2 = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .expect("ask2 timeout")
        .unwrap();
    assert_eq!(ask2.name, "bash");
    assert!(rt.handle.skills_dirty());

    // While Turn 1 is actively blocked waiting on permission ask2, submit /perm-skill!
    // preview_fresh_skills reads ExtensionOps directly without touching actor mailbox -> ZERO deadlock!
    timeout(
        Duration::from_secs(2),
        rt.handle_line("/perm-skill".into(), &mut view),
    )
    .await
    .expect("preflight must not deadlock active permission prompt");
    assert!(
        !view
            .systems
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.contains("unknown command")),
        "systems={:?}",
        view.systems.lock().unwrap()
    );
    assert!(view
        .skill_slash_entries
        .lock()
        .unwrap()
        .contains(&"perm-skill".to_string()));

    // Release ask2 (and bypass remaining prompts if any) so Turn 1 finishes and queued Turn 2 runs.
    rt.permission.set_bypass(true);
    assert!(ask2.respond_standard(PermissionDecision::Allow).is_ok());

    timeout(Duration::from_secs(10), async {
        let mut ended = 0usize;
        while ended < 2 {
            if matches!(
                events.recv().await.expect("events"),
                SessionEvent::TurnEnded { .. }
            ) {
                ended += 1;
            }
        }
    })
    .await
    .expect("both Turn 1 and queued Turn 2 finish");

    assert!(probe
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::User(u) if u.content.contains("PERM-QUEUED-BODY"))));
    let _ = rt.handle.shutdown().await;
}

#[tokio::test]
async fn rail_task_history_idle_completion_and_slow_query_keep_root_input_responsive() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "rail-root".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/rail-root.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    );
    let (queries_tx, mut queries_rx) = mpsc::unbounded_channel();
    let actor = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::ReadConfig { respond_to } => {
                    let _ = respond_to.send(test_committed_config());
                }
                SessionCommand::ListTasks { respond_to } => {
                    queries_tx.send(respond_to).unwrap();
                }
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::Delete { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::Shutdown => break,
                _ => panic!("rail metadata must not read logs, query tree tasks, or start a model"),
            }
        }
    });
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    *view.input_text.lock().unwrap() = Some("draft while loading".into());
    let draft = view.input_text.clone();
    let snapshots = view.rail_task_snapshots.clone();
    let modes = view.permission_modes.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });
    let first = timeout(Duration::from_secs(1), queries_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let initial_modes = modes.lock().unwrap().len();
    input_tx.send(InputEvent::CyclePermission).unwrap();
    timeout(Duration::from_secs(1), async {
        while modes.lock().unwrap().len() == initial_modes {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("root input must run while full metadata is pending");
    assert!(snapshots
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.state == crate::ui::RailTaskLoadState::Loading && s.records.is_none()));
    first
        .send(Ok(vec![tools::TaskRecordSnapshot {
            provenance: None,
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: "done".into(),
            tool_call_id: None,
            owner_session_id: Some("rail-root".into()),
            owner_agent_path: None,
            command: "finished command".into(),
            description: None,
            cwd: None,
            started_at_ms: 1,
            finished_at_ms: None,
            phase: tools::TaskPhase::Running,
            termination: None,
            cleanup_unconfirmed: false,
            output_drain_incomplete: false,
            log_availability: tools::LogAvailability::Unavailable,
            output_bytes: 0,
            tail_preview: String::new(),
            delivery: None,
            needs_model_delivery: false,
            origin_branch_active: true,
        }]))
        .unwrap();
    timeout(Duration::from_secs(1), async {
        while !snapshots
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.state == crate::ui::RailTaskLoadState::Ready)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    event_tx
        .send(SessionEvent::TaskCompleted {
            session_id: "rail-child".into(),
            task_id: "unrelated".into(),
            tool_call_id: None,
            label: "unrelated".into(),
            duration_ms: 1,
            termination: tools::TerminationReason::Exited(0),
            output_drain_incomplete: false,
            cleanup_unconfirmed: false,
            log_availability: tools::LogAvailability::Unavailable,
            summary: String::new(),
            correlation: None,
        })
        .unwrap();
    let initial_modes = modes.lock().unwrap().len();
    input_tx.send(InputEvent::CyclePermission).unwrap();
    timeout(Duration::from_secs(1), async {
        while modes.lock().unwrap().len() == initial_modes {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        queries_rx.try_recv().is_err(),
        "unrelated child must not start a root history query"
    );
    // A root completion must refresh even though no model turn is running.
    event_tx
        .send(SessionEvent::TaskCompleted {
            session_id: "rail-root".into(),
            task_id: "done".into(),
            tool_call_id: None,
            label: "done".into(),
            duration_ms: 1,
            termination: tools::TerminationReason::Exited(0),
            output_drain_incomplete: false,
            cleanup_unconfirmed: false,
            log_availability: tools::LogAvailability::Unavailable,
            summary: String::new(),
            correlation: None,
        })
        .unwrap();
    let pending = timeout(Duration::from_secs(1), queries_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        queries_rx.try_recv().is_err(),
        "unrelated child must not invalidate root history"
    );
    pending.send(Err("metadata unavailable".into())).unwrap();
    timeout(Duration::from_secs(1), async {
        loop {
            if snapshots
                .lock()
                .unwrap()
                .iter()
                .any(|snapshot| snapshot.state == crate::ui::RailTaskLoadState::Failed)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the failed idle refresh must publish its status");
    {
        let snapshots = snapshots.lock().unwrap();
        for snapshot in snapshots.iter().rev().take(2) {
            let record = &snapshot.records.as_ref().unwrap()[0];
            assert_eq!(record.id, "done");
            assert_eq!(
                record.phase,
                tools::TaskPhase::Terminal,
                "{:?}",
                snapshot.state
            );
            assert_eq!(
                record.termination,
                Some(tools::TerminationReason::Exited(0))
            );
        }
    }
    event_tx
        .send(SessionEvent::TaskStarted {
            origin: tools::TaskOrigin::Background,
            detached: false,
            session_id: "rail-root".into(),
            task_id: "next".into(),
            command: "next command".into(),
            description: None,
            tool_call_id: None,
            cwd: None,
            started_at_ms: 3,
            correlation: None,
        })
        .unwrap();
    let pending = timeout(Duration::from_secs(1), queries_rx.recv())
        .await
        .unwrap()
        .unwrap();
    input_tx
        .send(InputEvent::CtrlC {
            queue_edit_aborted: false,
            editing_prompt_id: None,
            edit_stash: None,
        })
        .unwrap();
    timeout(Duration::from_secs(1), async {
        while draft.lock().unwrap().as_deref() != Some("") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancel must clear the root draft without awaiting metadata");
    input_tx.send(InputEvent::Eof).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), ui)
            .await
            .expect("close must not await metadata")
            .unwrap(),
        0
    );
    tokio::task::yield_now().await;
    assert!(
        pending.is_closed(),
        "leaving the session must abort metadata query"
    );
    actor.await.unwrap();
}

struct SharedTuiView(Arc<Mutex<TuiView>>);

impl SessionView for SharedTuiView {
    fn echo_user(&mut self, text: &str) {
        self.0.lock().unwrap().echo_user(text);
    }
    fn echo_skill_user(&mut self, prompt_id: &str, name: &str, original_input: &str) {
        self.0
            .lock()
            .unwrap()
            .echo_skill_user(prompt_id, name, original_input);
    }
    fn begin_turn(&mut self) {
        self.0.lock().unwrap().begin_turn();
    }
    fn apply_event(&mut self, event: &SessionEvent) {
        self.0.lock().unwrap().apply_event(event);
    }
    fn system(&mut self, text: &str, kind: SystemKind) {
        self.0.lock().unwrap().system(text, kind);
    }
    fn set_permission_ask(&mut self, ask: Option<(&str, &str)>) {
        self.0.lock().unwrap().set_permission_ask(ask);
    }
    fn set_permission_preview(&mut self, name: &str, preview: &tools::PermissionPreview) {
        self.0.lock().unwrap().set_permission_preview(name, preview);
    }
    fn set_permission_card(&mut self, card: Option<&crate::ui::PermissionCardSnapshot>) {
        self.0.lock().unwrap().set_permission_card(card);
    }
    fn set_permission_guidance(&mut self, prompt_id: uuid::Uuid, active: bool) {
        self.0
            .lock()
            .unwrap()
            .set_permission_guidance(prompt_id, active);
    }
    fn permission_resolved(&mut self, allowed: bool) {
        self.0.lock().unwrap().permission_resolved(allowed);
    }
    fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool, auto_approve: bool) {
        self.0
            .lock()
            .unwrap()
            .set_permission_mode(bypass, accept_edits, auto_approve);
    }
    fn bind_permission_session(
        &mut self,
        session_id: &str,
        workspace: Option<&protocol::WorkspaceIdentity>,
    ) {
        self.0
            .lock()
            .unwrap()
            .bind_permission_session(session_id, workspace);
    }
    fn permission_view_session_id(&self) -> Option<String> {
        self.0.lock().unwrap().permission_view_session_id()
    }
    fn set_follow_up_behavior(&mut self, behavior: FollowUpBehavior) {
        self.0.lock().unwrap().set_follow_up_behavior(behavior);
    }
    fn set_theme(&mut self, theme: ThemePreference) {
        self.0.lock().unwrap().set_theme(theme);
    }
    fn set_run_edit_cards(&mut self, cards: RunEditCards) {
        self.0.lock().unwrap().set_run_edit_cards(cards);
    }
    fn set_show_timestamps(&mut self, show: ShowTimestamps) {
        self.0.lock().unwrap().set_show_timestamps(show);
    }
    fn set_cancelling(&mut self) {
        self.0.lock().unwrap().set_cancelling();
    }
    fn clear_cancelling(&mut self) {
        self.0.lock().unwrap().clear_cancelling();
    }
    fn set_queue(&mut self, queue: &PromptQueueView) {
        self.0.lock().unwrap().set_queue(queue);
    }
    fn set_model(&mut self, model: &str) {
        self.0.lock().unwrap().set_model(model);
    }
    fn set_model_footer(
        &mut self,
        model_id: &str,
        provider: &str,
        provider_count: usize,
        thinking: Option<&str>,
    ) {
        self.0
            .lock()
            .unwrap()
            .set_model_footer(model_id, provider, provider_count, thinking);
    }
    fn set_header(&mut self, branch: Option<&str>, cwd: &std::path::Path) {
        self.0.lock().unwrap().set_header(branch, cwd);
    }
    fn set_context_window(&mut self, window: Option<u64>) {
        self.0.lock().unwrap().set_context_window(window);
    }
    fn set_auto_compact_threshold_percent(&mut self, percent: u8) {
        self.0
            .lock()
            .unwrap()
            .set_auto_compact_threshold_percent(percent);
    }
    fn replace_items(&mut self, items: &[ConversationItem]) {
        self.0.lock().unwrap().replace_items(items);
    }
    fn set_subagents(&mut self, snapshots: &[tools::AgentSnapshot]) {
        self.0.lock().unwrap().set_subagents(snapshots);
    }
    fn set_running_tasks(&mut self, tasks: &[tools::RunningTaskSnapshot]) {
        self.0.lock().unwrap().set_running_tasks(tasks);
    }
    fn seed_child_tasks(&mut self, tasks: HashSet<(String, String)>) {
        self.0.lock().unwrap().seed_child_tasks(tasks);
    }
    fn bind_rail_tasks(&mut self, session_id: &str, binding_generation: u64) {
        self.0
            .lock()
            .unwrap()
            .bind_rail_tasks(session_id, binding_generation);
    }
    fn set_rail_task_snapshot(&mut self, snapshot: &crate::ui::RailTaskSnapshot) {
        self.0.lock().unwrap().set_rail_task_snapshot(snapshot);
    }
    fn take_rail_task_refresh_request(&mut self) -> bool {
        self.0.lock().unwrap().take_rail_task_refresh_request()
    }
    fn rail_task_metadata_demand(&self) -> bool {
        self.0.lock().unwrap().rail_task_metadata_demand()
    }
    fn bind_changes(&mut self, session_id: &str) {
        self.0.lock().unwrap().bind_changes(session_id);
    }
    fn set_changes(&mut self, snapshot: &tools::TurnDiffSnapshot) {
        self.0.lock().unwrap().set_changes(snapshot);
    }
    fn set_changes_parent_name(&mut self, name: Option<&str>) {
        self.0.lock().unwrap().set_changes_parent_name(name);
    }
    fn needs_running_task_poll(&self) -> bool {
        self.0.lock().unwrap().needs_running_task_poll()
    }
    fn bind_subagent_reader(&mut self, reader: Option<Arc<dyn tools::AgentControl>>) {
        self.0.lock().unwrap().bind_subagent_reader(reader);
    }
    fn reset_for_session(&mut self) {
        self.0.lock().unwrap().reset_for_session();
    }
    fn reset_usage(&mut self) {
        self.0.lock().unwrap().reset_usage();
    }
    fn frame_interval(&self) -> Duration {
        Duration::from_millis(5)
    }
    fn tick(&mut self, now: std::time::Instant) {
        self.0.lock().unwrap().tick(now);
    }
    fn input_is_empty(&self) -> bool {
        self.0.lock().unwrap().input_is_empty()
    }
    fn input_text(&self) -> String {
        self.0.lock().unwrap().input_text()
    }
    fn clear_input(&mut self) {
        self.0.lock().unwrap().clear_input();
    }
    fn set_input(&mut self, text: &str) {
        self.0.lock().unwrap().set_input(text);
    }
    fn take_input(&mut self) -> Option<String> {
        self.0.lock().unwrap().take_input()
    }
    fn input_draft(&self) -> ComposerDraft {
        self.0.lock().unwrap().input_draft()
    }
    fn set_input_draft(&mut self, draft: &ComposerDraft) {
        self.0.lock().unwrap().set_input_draft(draft);
    }
    fn take_input_submission(&mut self) -> Option<crate::ui::Submission> {
        self.0.lock().unwrap().take_input_submission()
    }
    fn set_ui_operation(&mut self, operation: Option<UiOperation>) {
        self.0.lock().unwrap().set_ui_operation(operation);
    }
    fn set_session_replace_pending(&mut self, pending: bool) {
        self.0.lock().unwrap().set_session_replace_pending(pending);
    }
    fn toast(&mut self, text: &str, duration: Duration, kind: ToastKind) {
        self.0.lock().unwrap().toast(text, duration, kind);
    }
    fn set_skill_slash_entries(&mut self, entries: &[SkillSlashEntry]) {
        self.0.lock().unwrap().set_skill_slash_entries(entries);
    }
    fn overlay(&mut self, cmd: OverlayCommand) -> OverlayAck {
        self.0.lock().unwrap().overlay(cmd)
    }
    fn overlay_open(&self, kind: OverlayKind) -> bool {
        self.0.lock().unwrap().overlay_open(kind)
    }
    fn hosts_overlays(&self) -> bool {
        self.0.lock().unwrap().hosts_overlays()
    }
    fn subagent_submit_settled(
        &mut self,
        session_id: &str,
        draft_generation: u64,
        outcome: Result<(), String>,
    ) {
        self.0
            .lock()
            .unwrap()
            .subagent_submit_settled(session_id, draft_generation, outcome);
    }
    fn subagent_cancel_settled(
        &mut self,
        session_id: &str,
        expected_turn_id: Option<&str>,
        outcome: shell::HostCancelOutcome,
    ) {
        self.0
            .lock()
            .unwrap()
            .subagent_cancel_settled(session_id, expected_turn_id, outcome);
    }
    fn upgrade_subagent_to_live(&mut self, session_id: &str, agent_path: &str) {
        self.0
            .lock()
            .unwrap()
            .upgrade_subagent_to_live(session_id, agent_path);
    }
}

impl TerminalEvents for SharedTuiView {
    fn handle_terminal_at(
        &mut self,
        event: crossterm::event::Event,
        captured_at: std::time::Instant,
    ) -> Option<InputEvent> {
        self.0
            .lock()
            .unwrap()
            .handle_terminal_at(event, captured_at)
    }
}

struct MockSubagentControl {
    snapshots: Vec<tools::AgentSnapshot>,
    submit_calls: AtomicUsize,
    submit_rx: Mutex<
        std::collections::VecDeque<
            oneshot::Receiver<Result<tools::SubagentUserSubmitOutcome, tools::SubagentError>>,
        >,
    >,
    submit_entered: Notify,
    cancel_calls: AtomicUsize,
    cancel_args: Mutex<Vec<(String, String, Option<String>)>>,
    cancel_rx: Mutex<
        std::collections::VecDeque<
            oneshot::Receiver<Result<tools::HostCancelOutcome, tools::SubagentError>>,
        >,
    >,
    cancel_entered: Notify,
}

impl MockSubagentControl {
    fn new(snapshots: Vec<tools::AgentSnapshot>) -> Self {
        Self {
            snapshots,
            submit_calls: AtomicUsize::new(0),
            submit_rx: Mutex::new(std::collections::VecDeque::new()),
            submit_entered: Notify::new(),
            cancel_calls: AtomicUsize::new(0),
            cancel_args: Mutex::new(Vec::new()),
            cancel_rx: Mutex::new(std::collections::VecDeque::new()),
            cancel_entered: Notify::new(),
        }
    }

    fn push_submit_gate(
        &self,
    ) -> oneshot::Sender<Result<tools::SubagentUserSubmitOutcome, tools::SubagentError>> {
        let (tx, rx) = oneshot::channel();
        self.submit_rx.lock().unwrap().push_back(rx);
        tx
    }

    fn push_cancel_gate(
        &self,
    ) -> oneshot::Sender<Result<tools::HostCancelOutcome, tools::SubagentError>> {
        let (tx, rx) = oneshot::channel();
        self.cancel_rx.lock().unwrap().push_back(rx);
        tx
    }
}

#[async_trait::async_trait]
impl tools::AgentControl for MockSubagentControl {
    async fn spawn_agent(
        &self,
        _: &str,
        _: String,
        _: Option<&str>,
        _: Option<tools::ForkTurns>,
        _: Option<&str>,
        _: Option<&str>,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentSpawnResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn send_agent_message(
        &self,
        _: &str,
        _: String,
        _: tools::AgentMessageMode,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentSendResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn interrupt_agent(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentInterruptResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn cancel_subagent_turn(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Result<tools::HostCancelOutcome, tools::SubagentError> {
        self.cancel_calls.fetch_add(1, Ordering::SeqCst);
        self.cancel_args.lock().unwrap().push((
            root_session_id.to_string(),
            target_session_id.to_string(),
            expected_turn_id.map(str::to_string),
        ));
        let rx = self.cancel_rx.lock().unwrap().pop_front();
        self.cancel_entered.notify_one();
        match rx {
            Some(rx) => rx
                .await
                .unwrap_or_else(|_| Err(tools::SubagentError::Runtime("gate dropped".into()))),
            None => Ok(tools::HostCancelOutcome::Confirmed),
        }
    }
    async fn submit_subagent_user_message(
        &self,
        _: &str,
        _: &str,
        _: String,
        _: Vec<ImageSpan>,
        _: Option<&str>,
    ) -> Result<tools::SubagentUserSubmitOutcome, tools::SubagentError> {
        self.submit_calls.fetch_add(1, Ordering::SeqCst);
        let rx = self.submit_rx.lock().unwrap().pop_front();
        self.submit_entered.notify_one();
        match rx {
            Some(rx) => rx
                .await
                .unwrap_or_else(|_| Err(tools::SubagentError::Runtime("gate dropped".into()))),
            None => Ok(tools::SubagentUserSubmitOutcome::StartedTurn {
                turn_id: "turn-new".into(),
            }),
        }
    }
    async fn list_agents(
        &self,
        _: Option<&str>,
    ) -> Result<tools::AgentListResult, tools::SubagentError> {
        Ok(tools::AgentListResult::default())
    }
    async fn wait_agent(
        &self,
        _: u64,
        _: &tokio_util::sync::CancellationToken,
    ) -> Result<tools::AgentWaitResult, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn terminate_agent(
        &self,
        _: &str,
    ) -> Result<tools::TreeCleanupReport, tools::SubagentError> {
        Ok(tools::TreeCleanupReport::default())
    }
    async fn shutdown_descendants(&self) -> Result<tools::TreeCleanupReport, tools::SubagentError> {
        Ok(tools::TreeCleanupReport::default())
    }
    async fn snapshots(&self) -> Result<Vec<tools::AgentSnapshot>, tools::SubagentError> {
        Ok(self.snapshots.clone())
    }
    fn has_open_agents(&self) -> bool {
        !self.snapshots.is_empty()
    }
    fn read_transcript(&self, _: &str) -> Result<Vec<ConversationItem>, tools::SubagentError> {
        Ok(Vec::new())
    }
    async fn list_tree_tasks(
        &self,
    ) -> Result<Vec<tools::TaskRecordSnapshot>, tools::SubagentError> {
        Ok(Vec::new())
    }
    async fn read_tree_task_log_page(
        &self,
        _: Option<&str>,
        _: &str,
        _: u64,
        _: usize,
    ) -> Result<tools::TaskLogPage, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
    async fn kill_tree_task(
        &self,
        _: Option<&str>,
        _: &str,
    ) -> Result<tools::KillOutcome, tools::SubagentError> {
        Err(tools::SubagentError::Runtime("unused".into()))
    }
}

#[tokio::test]
async fn new_session_does_not_cancel_active_work_before_confirmation() {
    use crate::tui::test_support::{key, key_enter};
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("original.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    handle
        .push_item(ConversationItem::user("earlier question"))
        .await
        .unwrap();
    let control = Arc::new(MockSubagentControl::new(vec![test_subagent_snapshot(
        &handle.session_id(),
        "worker",
        "/root/worker",
        tools::AgentStatus::Running,
        Some("turn"),
    )]));
    let mut rt = runtime_with_handle(handle.with_test_agent_control(control));
    let mut view = TuiView::headless_for_test(80, 24);
    rt.queue.running_prompt_id = Some("busy".into());
    rt.dispatch_input(InputEvent::Line("/new --no-worktree".into()), &mut view)
        .await;
    assert!(rt.replace_phase.is_none() && rt.cancel_wait.is_none());
    view.draw().unwrap();
    let cancel = view.handle_crossterm(key_enter()).unwrap();
    assert_eq!(cancel, InputEvent::NewSessionDecision(None));
    rt.dispatch_input(cancel, &mut view).await;
    assert!(rt.replace_phase.is_none() && rt.cancel_wait.is_none());

    // The worktree picker must reach the same guard. A delayed confirmation
    // from a different session cannot apply to this one.
    rt.dispatch_input(
        InputEvent::ForkConfirm {
            kind: crate::ui::WorktreeChoiceKind::New,
            worktree: false,
            remember: Some(crate::config::WorktreePreference::Never),
            title: None,
        },
        &mut view,
    )
    .await;
    assert!(rt.replace_phase.is_none() && rt.cancel_wait.is_none());
    view.draw().unwrap();
    let Some(InputEvent::NewSessionDecision(Some(choice))) = view.handle_crossterm(key('y')) else {
        panic!("missing new session confirmation")
    };
    assert_eq!(
        choice.remember,
        Some(crate::config::WorktreePreference::Never)
    );
    let mut stale = choice.clone();
    stale.source_session_id = "old".into();
    rt.dispatch_input(InputEvent::NewSessionDecision(Some(stale)), &mut view)
        .await;
    assert!(rt.replace_phase.is_none() && rt.cancel_wait.is_none());
    rt.dispatch_input(InputEvent::NewSessionDecision(Some(choice)), &mut view)
        .await;
    assert!(rt.replace_phase.is_some() && rt.cancel_wait.is_some());
    rt.handle.retire().await.unwrap();
}

pub(crate) fn test_subagent_snapshot(
    root_session_id: &str,
    session_id: &str,
    canonical_path: &str,
    status: tools::AgentStatus,
    active_turn_id: Option<&str>,
) -> tools::AgentSnapshot {
    tools::AgentSnapshot {
        root_session_id: root_session_id.into(),
        session_id: session_id.into(),
        parent_session_id: root_session_id.into(),
        canonical_path: canonical_path.into(),
        task_name: canonical_path.rsplit('/').next().unwrap_or("child").into(),
        role_name: "default".into(),
        status,
        resident: true,
        resumable: true,
        last_turn_id: Some("turn-0".into()),
        active_turn_id: active_turn_id.map(str::to_string),
        message: None,
        result_truncated: false,
        session_path: None,
        reload_failure: None,
        task_line: None,
        activity_name: None,
        activity_summary: None,
        segment_started_at: None,
        segment_elapsed_ms: None,
        waiting_for_approval: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_manual_compact_allows_child_steer_at_safe_point_and_idle_skill() {
    use tools::SubagentUserSubmitOutcome::{StartedTurn, SteeredTurn};

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let skill = cwd.join(".tandrio/skills/check");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: check\ndescription: Check files\n---\nCHECK-FILE $ARGUMENTS\n",
    )
    .unwrap();
    let roots = DiscoveryRoots {
        cwd: cwd.clone(),
        ..Default::default()
    };
    let catalog = discover(&roots, &SkillsConfig::default()).unwrap();

    let steer_accepted = Arc::new(Notify::new());
    let child_started = Arc::new(Notify::new());
    let child_release = Arc::new(Notify::new());
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let (root, _) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "spawn",
                "spawn_agent",
                r#"{"task_name":"worker","message":"review","fork_turns":"none"}"#,
            )],
        ),
        completed_text("worker started"),
        gated_text(
            &compact_started,
            &compact_release,
            &format!(
                "summary of the work {}",
                sampler::scripted::summary_body(980)
            ),
        ),
    ]);
    let (child, probe) = scripted_handle(vec![
        gated_text(&child_started, &child_release, "first sample"),
        completed_text("review updated"),
        completed_text("skill ran"),
    ]);
    let child = Mutex::new(Some(child));
    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: cwd.join("sessions"),
        })
        .with_subagents(true)
        .with_file_op_lock(tools::FileOpLock::new())
        .with_child_config_resolver(Arc::new(NoopChildConfigResolver))
        .with_child_sampler_factory(move |_| child.lock().unwrap().take().unwrap())
        .with_child_observer({
            let accepted = steer_accepted.clone();
            move |child| {
                child.set_subagent_taint_test_hold(Some(shell::session::SubagentTaintTestHold {
                    started: accepted.clone(),
                    release: Arc::new(Notify::new()),
                }));
            }
        })
        .with_sampler_override(root);
    let handle = AgentHost::new_session(
        cwd,
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        wiring,
    )
    .await
    .unwrap();
    handle
        .extensions()
        .configure_skills(SkillsConfig::default(), roots, Arc::new(catalog));
    let control = handle.agent_control().unwrap();
    let spawn = handle.submit_prompt("launch worker".into()).unwrap();
    timeout(Duration::from_secs(5), child_started.notified())
        .await
        .unwrap();
    assert!(matches!(
        spawn.completion.await.unwrap(),
        TurnOutcome::Completed { .. }
    ));
    let worker = control
        .snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.canonical_path == "/root/worker")
        .unwrap();
    let turn = worker.active_turn_id.unwrap();
    let mut rt = runtime_with_handle(handle);
    let mut view = RecordingView::new();
    rt.dispatch_input(InputEvent::Line("/compact".into()), &mut view)
        .await;
    timeout(Duration::from_secs(5), compact_started.notified())
        .await
        .expect("root summarizer started");
    let steer = "inspect this file first";
    rt.dispatch_input(
        InputEvent::SubagentSubmit {
            root_session_id: rt.handle.session_id(),
            session_id: worker.session_id.clone(),
            agent_path: worker.canonical_path.clone(),
            expected_turn_id: Some(turn.clone()),
            draft_generation: 1,
            submission: crate::ui::Submission {
                text: steer.into(),
                command_text: steer.into(),
                image_spans: vec![],
            },
        },
        &mut view,
    )
    .await;
    // Acceptance precedes injection. The submit receipt is sent only after
    // the running sample finishes and the child drains the steer.
    timeout(Duration::from_secs(3), steer_accepted.notified())
        .await
        .unwrap();
    assert_eq!(probe.captured_requests().len(), 1);
    assert!(rt.subagent_submit_rx.try_recv().is_err());
    child_release.notify_one();
    let receipt = timeout(Duration::from_secs(3), rt.subagent_submit_rx.recv())
        .await
        .expect("steer accepted before root compaction finishes")
        .unwrap();
    assert_eq!(
        receipt.outcome.unwrap(),
        SteeredTurn {
            turn_id: turn.clone()
        }
    );
    timeout(Duration::from_secs(5), async {
        loop {
            if control.snapshots().await.unwrap().iter().any(|row| {
                row.session_id == worker.session_id
                    && row.status == tools::AgentStatus::Completed
                    && row.last_turn_id.as_ref() == Some(&turn)
            }) {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("steered child finished its original turn");
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].items.iter().any(|item| matches!(item,
        ConversationItem::User(user) if user.content == steer)));

    rt.dispatch_input(
        InputEvent::SubagentSkillInvoke {
            root_session_id: rt.handle.session_id(),
            session_id: worker.session_id,
            agent_path: worker.canonical_path,
            expected_turn_id: None,
            draft_generation: 2,
            name: "check".into(),
            args: "src/lib.rs".into(),
            original_input: "/check src/lib.rs".into(),
            image_spans: vec![],
        },
        &mut view,
    )
    .await;
    let receipt = timeout(Duration::from_secs(3), rt.subagent_submit_rx.recv())
        .await
        .expect("skill accepted before root compaction finishes")
        .unwrap();
    assert!(matches!(receipt.outcome.unwrap(), StartedTurn { turn_id } if turn_id != turn));
    wait_until(
        || probe.captured_requests().len() >= 3,
        "child skill sample",
    )
    .await;
    assert!(probe.captured_requests()[2]
        .items
        .iter()
        .any(|item| matches!(item,
        ConversationItem::User(user) if user.content.contains("CHECK-FILE src/lib.rs"))));
    assert!(matches!(
        rt.compact_rx.as_mut().unwrap().try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    compact_release.notify_one();
    timeout(Duration::from_secs(5), rt.compact_rx.take().unwrap())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    rt.handle.retire().await.unwrap();
}

#[tokio::test]
async fn subagent_late_submit_failure_preserves_newer_draft_and_blocks_during_root_global_ops() {
    let snap_a = test_subagent_snapshot(
        "root-sub-1",
        "sid-a",
        "/root/a",
        tools::AgentStatus::Completed,
        None,
    );
    let control = Arc::new(MockSubagentControl::new(vec![snap_a]));
    let submit_gate = control.push_submit_gate();

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "root-sub-1".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/root-sub-1.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .with_test_agent_control(Arc::clone(&control) as Arc<dyn tools::AgentControl>);

    let compact_hold = Arc::new(Notify::new());
    let compact_hold_actor = Arc::clone(&compact_hold);
    let compact_entered = Arc::new(Notify::new());
    let compact_entered_actor = Arc::clone(&compact_entered);
    let rewind_hold = Arc::new(Notify::new());
    let rewind_hold_actor = Arc::clone(&rewind_hold);
    let rewind_entered = Arc::new(Notify::new());
    let rewind_entered_actor = Arc::clone(&rewind_entered);
    let actor = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::Compact { respond_to, .. } => {
                    let held = compact_hold_actor.notified();
                    tokio::pin!(held);
                    held.as_mut().enable();
                    compact_entered_actor.notify_one();
                    held.await;
                    let _ = respond_to.send(Ok(false));
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let held = rewind_hold_actor.notified();
                    tokio::pin!(held);
                    held.as_mut().enable();
                    rewind_entered_actor.notify_one();
                    held.await;
                    let _ = respond_to.send(RewindReport {
                        message: "no rewind".into(),
                        ..Default::default()
                    });
                }
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::Shutdown => break,
                _ => {}
            }
        }
    });

    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let (term_tx, term_rx) = terminal_event_channel();
    let tui = Arc::new(Mutex::new(TuiView::headless_for_test(100, 30)));
    let ui = {
        let tui = Arc::clone(&tui);
        tokio::spawn(async move {
            let mut view = SharedTuiView(tui);
            run_session_loop_with_factory(
                handle,
                events,
                permission,
                asks_rx,
                input_rx,
                Some(term_rx),
                None,
                test_sampler_config(),
                test_wiring(),
                hanging_factory(Arc::new(AtomicUsize::new(0))),
                &mut view,
            )
            .await
        })
    };

    // Enter subagent A view in TuiView.
    timeout(Duration::from_secs(1), async {
        while tui.lock().unwrap().subagent_rows().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    {
        let mut guard = tui.lock().unwrap();
        guard.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
        let _ = guard.handle_crossterm(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::from(KeyCode::Enter),
        ));
        let _ = guard.draw();
        assert_eq!(guard.active_subagent_path(), Some("/root/a"));
    }

    // Type "v1" and submit via Enter -> enters MockSubagentControl::submit_subagent_user_message.
    for ch in ['v', '1'] {
        term_tx
            .send(unprompted_terminal_event(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::from(KeyCode::Char(ch)),
            )))
            .unwrap();
    }
    term_tx
        .send(unprompted_terminal_event(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::from(KeyCode::Enter),
        )))
        .unwrap();
    timeout(Duration::from_secs(1), control.submit_entered.notified())
        .await
        .expect("submit entered");
    assert_eq!(control.submit_calls.load(Ordering::SeqCst), 1);

    // While submit is in flight, user edits draft (generation increments).
    for ch in ['-', 'v', '2'] {
        term_tx
            .send(unprompted_terminal_event(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::from(KeyCode::Char(ch)),
            )))
            .unwrap();
    }
    timeout(Duration::from_secs(1), async {
        while tui.lock().unwrap().input.buffer() != "v1-v2" {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // Release submit gate with failure -> newer draft "v1-v2" must NOT be overwritten.
    submit_gate
        .send(Err(tools::SubagentError::Runtime(
            "child unavailable".into(),
        )))
        .unwrap();
    timeout(Duration::from_secs(1), async {
        while tui.lock().unwrap().toast.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(tui.lock().unwrap().input.buffer(), "v1-v2");

    // The root actor is still waiting on /compact when the idle child accepts the draft.
    tui.lock().unwrap().toast = None;
    input_tx.send(InputEvent::Line("/compact".into())).unwrap();
    timeout(Duration::from_secs(1), compact_entered.notified())
        .await
        .unwrap();
    term_tx
        .send(unprompted_terminal_event(enter_key()))
        .unwrap();
    timeout(Duration::from_secs(1), control.submit_entered.notified())
        .await
        .expect("child submit during root compact");
    wait_until(
        || tui.lock().unwrap().input.is_empty(),
        "accepted child draft cleared",
    )
    .await;
    assert_eq!(control.submit_calls.load(Ordering::SeqCst), 2);
    assert!(tui.lock().unwrap().toast.is_none());

    compact_hold.notify_waiters();
    timeout(Duration::from_secs(1), async {
        sleep(Duration::from_millis(20)).await;
    })
    .await
    .unwrap();

    // Also verify RewindConfirm (rewind_rx) blocks subagent submit while keeping draft.
    {
        tui.lock().unwrap().set_input("retry after rewind");
    }
    input_tx
        .send(InputEvent::RewindConfirm { target: 0 })
        .unwrap();
    timeout(Duration::from_secs(1), rewind_entered.notified())
        .await
        .unwrap();
    term_tx
        .send(unprompted_terminal_event(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::from(KeyCode::Enter),
        )))
        .unwrap();
    timeout(Duration::from_secs(1), async {
        while tui.lock().unwrap().toast.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        control.submit_calls.load(Ordering::SeqCst),
        2,
        "subagent submit must be rejected while root /rewind is running"
    );
    assert_eq!(tui.lock().unwrap().input.buffer(), "retry after rewind");

    rewind_hold.notify_waiters();
    input_tx.send(InputEvent::Eof).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), ui).await.unwrap().unwrap(),
        0
    );
    actor.await.unwrap();
}

#[tokio::test]
async fn subagent_unhosted_commands_emit_readonly_system_text() {
    let snap_a = test_subagent_snapshot(
        "root-unhosted-1",
        "sid-a",
        "/root/a",
        tools::AgentStatus::Completed,
        None,
    );
    let control = Arc::new(MockSubagentControl::new(vec![snap_a]));
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "root-unhosted-1".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/root-unhosted-1.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .with_test_agent_control(Arc::clone(&control) as Arc<dyn tools::AgentControl>);

    let mut rt = runtime_with_handle(handle);
    let mut view = RecordingView::new();
    rt.dispatch_input(InputEvent::Line("/subagents".into()), &mut view)
        .await;
    rt.dispatch_input(InputEvent::Line("/agents".into()), &mut view)
        .await;
    let systems = view.systems.lock().unwrap();
    assert!(
        systems.iter().any(|s| s.contains("/root/a")),
        "expected /subagents summary in {systems:?}"
    );
    assert!(
        systems.iter().any(|s| s.contains("default")),
        "expected /agents role summary in {systems:?}"
    );
}

#[tokio::test]
async fn subagent_ctrl_c_dedupes_in_flight_and_keeps_unconfirmed_not_interrupted() {
    let snap_a = test_subagent_snapshot(
        "root-cancel-1",
        "sid-a",
        "/root/a",
        tools::AgentStatus::Running,
        Some("turn-a1"),
    );
    let snap_b = test_subagent_snapshot(
        "root-cancel-1",
        "sid-b",
        "/root/b",
        tools::AgentStatus::Running,
        Some("turn-b1"),
    );
    let control = Arc::new(MockSubagentControl::new(vec![snap_a, snap_b]));
    let first_cancel_gate = control.push_cancel_gate();
    let second_cancel_gate = control.push_cancel_gate();

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "root-cancel-1".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/root-cancel-1.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .with_test_agent_control(Arc::clone(&control) as Arc<dyn tools::AgentControl>);

    let actor = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(chat::HistorySnapshot::default()));
                }
                SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                    let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                    break;
                }
                SessionCommand::ConfirmShutdown { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                    break;
                }
                SessionCommand::Shutdown => break,
                _ => {}
            }
        }
    });

    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let (term_tx, term_rx) = terminal_event_channel();
    let tui = Arc::new(Mutex::new(TuiView::headless_for_test(100, 30)));
    let ui = {
        let tui = Arc::clone(&tui);
        tokio::spawn(async move {
            let mut view = SharedTuiView(tui);
            run_session_loop_with_factory(
                handle,
                events,
                permission,
                asks_rx,
                input_rx,
                Some(term_rx),
                None,
                test_sampler_config(),
                test_wiring(),
                hanging_factory(Arc::new(AtomicUsize::new(0))),
                &mut view,
            )
            .await
        })
    };

    // Enter subagent A.
    timeout(Duration::from_secs(1), async {
        while tui.lock().unwrap().subagent_rows().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    {
        let mut guard = tui.lock().unwrap();
        guard.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
        let _ = guard.handle_crossterm(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::from(KeyCode::Enter),
        ));
        let _ = guard.draw();
        assert_eq!(guard.active_subagent_path(), Some("/root/a"));
    }

    // Send Ctrl+C via terminal AND a duplicate SubagentCancel directly for same (session_id, turn_id).
    term_tx
        .send(unprompted_terminal_event(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        )))
        .unwrap();
    timeout(Duration::from_secs(1), control.cancel_entered.notified())
        .await
        .expect("first cancel entered");
    input_tx
        .send(InputEvent::SubagentCancel {
            root_session_id: "root-cancel-1".into(),
            session_id: "sid-a".into(),
            agent_path: "/root/a".into(),
            expected_turn_id: Some("turn-a1".into()),
        })
        .unwrap();
    tokio::task::yield_now().await;
    assert_eq!(
        control.cancel_calls.load(Ordering::SeqCst),
        1,
        "duplicate SubagentCancel for same (session_id, turn_id) must dedupe while in flight"
    );
    assert_eq!(
        tui.lock().unwrap().subagent_cancel_status_line(),
        Some("Stopping…")
    );

    // TimedOut shows feedback, clears Stopping…, and does NOT mark subagent A Interrupted.
    first_cancel_gate
        .send(Ok(tools::HostCancelOutcome::TimedOut))
        .unwrap();
    timeout(Duration::from_secs(1), async {
        while tui.lock().unwrap().subagent_cancel_status_line() == Some("Stopping…") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    {
        let guard = tui.lock().unwrap();
        assert!(guard.toast.is_some(), "TimedOut must display feedback");
        let snap_a_now = guard
            .subagent_rows()
            .iter()
            .find(|r| r.session_id == "sid-a")
            .unwrap();
        assert_eq!(
            snap_a_now.status,
            tools::AgentStatus::Running,
            "unconfirmed TimedOut must not mark subagent Interrupted"
        );
    }

    // Start another in-flight cancel on A, then switch to subagent B before late TimedOut returns.
    {
        tui.lock().unwrap().toast = None;
    }
    term_tx
        .send(unprompted_terminal_event(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        )))
        .unwrap();
    timeout(Duration::from_secs(1), control.cancel_entered.notified())
        .await
        .expect("second cancel entered");
    {
        let mut guard = tui.lock().unwrap();
        guard.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
        let _ = guard.handle_crossterm(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::from(KeyCode::Down),
        ));
        let _ = guard.handle_crossterm(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::from(KeyCode::Enter),
        ));
        let _ = guard.draw();
        assert_eq!(guard.active_subagent_path(), Some("/root/b"));
        guard.toast = None;
    }

    second_cancel_gate
        .send(Ok(tools::HostCancelOutcome::TimedOut))
        .unwrap();
    tokio::task::yield_now().await;
    sleep(Duration::from_millis(20)).await;
    {
        let guard = tui.lock().unwrap();
        assert_eq!(guard.active_subagent_path(), Some("/root/b"));
        assert_eq!(guard.subagent_cancel_status_line(), Some("Ctrl+C stop"));
        assert!(
            guard.toast.is_none(),
            "late cancel receipt for A must not mutate or toast on B view"
        );
    }

    input_tx.send(InputEvent::Eof).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), ui).await.unwrap().unwrap(),
        0
    );
    actor.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_dirty_skill_refreshes_live_catalog_and_invokes_via_slash() {
    struct LocalSkillSource {
        gate: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    }
    impl skills::DiscoverySource for LocalSkillSource {
        fn read(
            &self,
            path: PathBuf,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<u8>, skills::SkillSourceError>> + Send>,
        > {
            Box::pin(async move {
                match std::fs::read(&path) {
                    Ok(bytes) => Ok(bytes),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        Err(skills::SkillSourceError::not_found())
                    }
                    Err(err) => Err(skills::SkillSourceError::new(err.to_string())),
                }
            })
        }

        fn list(
            &self,
            path: PathBuf,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<skills::SkillSourceEntry>, skills::SkillSourceError>,
                    > + Send,
            >,
        > {
            let gate = self.gate.lock().unwrap().take();
            Box::pin(async move {
                if let Some((started, release)) = gate {
                    let released = release.notified();
                    tokio::pin!(released);
                    released.as_mut().enable();
                    started.notify_one();
                    released.await;
                }
                let entries = match std::fs::read_dir(&path) {
                    Ok(rd) => rd,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(Vec::new());
                    }
                    Err(err) => return Err(skills::SkillSourceError::new(err.to_string())),
                };
                let mut out = Vec::new();
                for entry in entries {
                    let entry =
                        entry.map_err(|err| skills::SkillSourceError::new(err.to_string()))?;
                    let is_dir = entry
                        .file_type()
                        .map_err(|err| skills::SkillSourceError::new(err.to_string()))?
                        .is_dir();
                    out.push(skills::SkillSourceEntry {
                        is_dir,
                        path: entry.path(),
                    });
                }
                Ok(out)
            })
        }
    }

    struct NoopChildResolver;

    #[async_trait::async_trait]
    impl shell::ChildConfigResolver for NoopChildResolver {
        async fn resolve(
            &self,
            _: &shell::PersistedChildConfig,
        ) -> Result<shell::ChildSessionConfig, shell::ReloadConfigError> {
            Err(shell::ReloadConfigError::SourceMissing)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let child_probes: Arc<Mutex<Vec<sampler::ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let child_probes_factory = Arc::clone(&child_probes);
    let (sampler, _) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![ToolCall {
                id: "spawn-worker".into(),
                name: "spawn_agent".into(),
                arguments: serde_json::json!({
                    "task_name": "worker",
                    "message": "init child",
                    "fork_turns": "none",
                })
                .to_string(),
            }],
        ),
        completed_text("root ok"),
    ]);
    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: root.join("storage"),
        })
        .with_skill_roots(None, None, None)
        .with_file_op_lock(tools::FileOpLock::new())
        .with_child_config_resolver(Arc::new(NoopChildResolver))
        .with_child_sampler_factory(move |_cfg| {
            let (child_sampler, child_probe) = scripted_handle(vec![
                completed_text("worker init ok"),
                completed_text("worker skill ok"),
            ]);
            child_probes_factory.lock().unwrap().push(child_probe);
            child_sampler
        })
        .with_sampler_override(sampler);
    let handle = AgentHost::new_session(
        ws.clone(),
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        wiring,
    )
    .await
    .expect("session");

    let source = Arc::new(LocalSkillSource {
        gate: Mutex::new(None),
    });
    handle
        .extensions()
        .set_discovery_source(Some(source.clone()));
    handle.extensions().configure_skills(
        skills::SkillsConfig::default(),
        skills::DiscoveryRoots {
            cwd: ws.clone(),
            git_root: None,
            user_dir: None,
            home: None,
            config_dir: None,
        },
        Arc::new(skills::SkillCatalog::default()),
    );

    // Spawn a real subagent /root/worker via root prompt before writing the new skill.
    let ctl = handle.agent_control().expect("manager control");
    let spawn_prompt = handle
        .submit_prompt("spawn worker".into())
        .expect("submit root spawn prompt");
    assert!(matches!(
        timeout(Duration::from_secs(5), spawn_prompt.completion)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));
    timeout(Duration::from_secs(3), async {
        while ctl
            .snapshots()
            .await
            .unwrap()
            .iter()
            .find(|s| s.canonical_path == "/root/worker")
            .is_none_or(|s| s.status == tools::AgentStatus::Running)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let ext = handle.extensions().clone();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let (term_tx, term_rx) = terminal_event_channel();
    let tui = Arc::new(Mutex::new(TuiView::headless_for_test(100, 30)));
    let ui = {
        let tui = Arc::clone(&tui);
        tokio::spawn(async move {
            let mut view = SharedTuiView(tui);
            run_session_loop_with_factory(
                handle,
                events,
                permission,
                asks_rx,
                input_rx,
                Some(term_rx),
                None,
                test_sampler_config(),
                test_wiring(),
                hanging_factory(Arc::new(AtomicUsize::new(0))),
                &mut view,
            )
            .await
        })
    };

    // Enter /root/worker view while TuiView::skill_slash is empty.
    timeout(Duration::from_secs(2), async {
        while tui.lock().unwrap().subagent_rows().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    {
        let mut guard = tui.lock().unwrap();
        guard.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
        let _ = guard.handle_crossterm(enter_key());
        let _ = guard.draw();
        assert_eq!(guard.active_subagent_path(), Some("/root/worker"));
    }

    // Write fresh skill on disk and mark skills_dirty on the root host (no /reload).
    let skill_dir = ws.join(".tandrio/skills/fresh-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: fresh-skill\ndescription: Fresh\n---\nFRESH-SKILL-BODY $ARGUMENTS\n",
    )
    .unwrap();
    let scan_started = Arc::new(tokio::sync::Notify::new());
    let scan_release = Arc::new(tokio::sync::Notify::new());
    *source.gate.lock().unwrap() = Some((scan_started.clone(), scan_release.clone()));
    ext.mark_skills_dirty();

    // Type `/fresh-skill hello` directly in TuiView while skill_slash has NOT refreshed yet, then Enter.
    for ch in "/fresh-skill hello".chars() {
        term_tx
            .send(unprompted_terminal_event(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::from(KeyCode::Char(ch)),
            )))
            .unwrap();
    }
    timeout(Duration::from_secs(2), async {
        while tui.lock().unwrap().input.buffer() != "/fresh-skill hello" {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let image = protocol::ImageRef::remote("https://example.test/skill-attachment.png").unwrap();
    assert!(tui.lock().unwrap().input.insert_image(image.clone()));
    term_tx
        .send(unprompted_terminal_event(enter_key()))
        .unwrap();

    timeout(Duration::from_secs(2), scan_started.notified())
        .await
        .expect("skill scan started");
    term_tx
        .send(unprompted_terminal_event(crossterm::event::Event::Key(
            KeyCode::Esc.into(),
        )))
        .unwrap();
    let returned = timeout(Duration::from_secs(2), async {
        while tui.lock().unwrap().active_subagent_path().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    scan_release.notify_one();
    returned.expect("Esc must return to root while child skill discovery is pending");
    {
        let mut view = tui.lock().unwrap();
        view.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
        view.handle_crossterm(enter_key());
        view.draw().unwrap();
        assert_eq!(view.active_subagent_path(), Some("/root/worker"));
    }

    // Child probe must receive expanded skill turn, live ExtensionOps catalog must refresh, and draft clears.
    timeout(Duration::from_secs(5), async {
        loop {
            let sent = {
                let probes = child_probes.lock().unwrap();
                probes.first().is_some_and(|probe| {
                    probe.requests.lock().unwrap().iter().any(|req| {
                        req.items.iter().any(|item| {
                            matches!(item, ConversationItem::User(u) if u.content.contains("FRESH-SKILL-BODY hello") && u.images == std::slice::from_ref(&image))
                        })
                    })
                })
            };
            if sent && tui.lock().unwrap().input.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dirty skill must refresh live catalog and invoke child turn");
    assert!(!ext.skills_dirty());
    assert!(ext.skills_status().iter().any(|s| s.name == "fresh-skill"));
    assert!(
        tui.lock().unwrap().toast.is_none(),
        "dirty skill invocation must not show Only available in root session toast"
    );

    input_tx.send(InputEvent::Eof).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), ui).await.unwrap().unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_tui_steer_preserves_model_turn_result_and_ctrl_c_allows_new_human_turn() {
    use protocol::{AgentMessageKind, AgentTurnStatus};
    use tools::AgentStatus;

    const WORKER: &str = "/root/worker";
    const STEER: &str = "review the previous draft instead";
    const HUMAN: &str = "start the new direction";
    const TAIL: &str = "FINAL-TAIL";
    let long_result = format!("RESULT-START {} {TAIL}", "复核".repeat(7000));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let second_started = Arc::new(Notify::new());
    let accepted = Arc::new(Notify::new());
    let (child_sampler, child_probe) = scripted_handle(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("before steer", vec![]),
            }],
        },
        completed_text(&long_result),
        ScriptedResponse::Gated {
            started: second_started.clone(),
            release: Arc::new(Notify::new()),
            events: vec![],
        },
        completed_text("human finished"),
    ]);
    let child_sampler = Mutex::new(Some(child_sampler));
    // Keep the parent checkpoint open until the child has started and
    // the additional follow-up has been accepted.
    let finish_parent = Arc::new(Notify::new());
    let (root_sampler, root_probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "spawn-worker",
                "spawn_agent",
                r#"{"task_name":"worker","message":"initial model work","fork_turns":"none"}"#,
            )],
        ),
        completed_text("worker started"),
        completed_with_calls(
            "",
            vec![tool_call(
                "list-worker",
                "list_agents",
                r#"{"path_prefix":"/root/worker"}"#,
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call(
                "follow-up",
                "send_agent_message",
                r#"{"target":"/root/worker","message":"second model turn","mode":"queue"}"#,
            )],
        ),
        ScriptedResponse::Gated {
            started: Arc::new(Notify::new()),
            release: finish_parent.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("follow-up sent", vec![]),
            }],
        },
        completed_text("notices inspected"),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let workspace = std::fs::canonicalize(dir.path()).unwrap();
    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: workspace.join("sessions"),
        })
        .with_skill_roots(None, None, None)
        .with_subagents(true)
        .with_file_op_lock(tools::FileOpLock::new())
        .with_child_config_resolver(Arc::new(NoopChildConfigResolver))
        .with_child_sampler_factory(move |_| {
            child_sampler
                .lock()
                .unwrap()
                .take()
                .expect("one child sampler")
        })
        .with_child_observer({
            let accepted = accepted.clone();
            move |child| {
                child.set_subagent_taint_test_hold(Some(shell::session::SubagentTaintTestHold {
                    started: accepted.clone(),
                    release: Arc::new(Notify::new()),
                }));
            }
        })
        .with_sampler_override(root_sampler);
    let handle = AgentHost::new_session(
        workspace,
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        wiring,
    )
    .await
    .unwrap();
    let control = handle.agent_control().unwrap();
    let root_path = handle.session_path();
    let spawn = handle.submit_prompt("launch worker".into()).unwrap();
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(5), spawn.completion)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));
    let initial_turn = control
        .snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.canonical_path == WORKER)
        .unwrap()
        .active_turn_id
        .unwrap();
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let (term_tx, term_rx) = terminal_event_channel();
    let tui = Arc::new(Mutex::new(TuiView::headless_for_test(100, 30)));
    let ui = {
        let tui = tui.clone();
        tokio::spawn(async move {
            run_session_loop_with_factory(
                handle,
                events,
                permission,
                asks_rx,
                input_rx,
                Some(term_rx),
                None,
                test_sampler_config(),
                test_wiring(),
                hanging_factory(Arc::new(AtomicUsize::new(0))),
                &mut SharedTuiView(tui),
            )
            .await
        })
    };
    let wait_for_parent_notice = |turn_id: String| {
        let path = root_path.clone();
        async move {
            timeout(Duration::from_secs(5), async {
                loop {
                    let history = tokio::fs::read_to_string(&path).await.unwrap();
                    if history.lines().filter_map(|line| serde_json::from_str::<ConversationItem>(line).ok()).any(|item| {
                        matches!(item, ConversationItem::AgentMessage(msg) if msg.kind == AgentMessageKind::TurnResult && msg.turn_id.as_deref() == Some(turn_id.as_str()))
                    }) {
                        break;
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            }).await.expect("model turn notice should be persisted in the parent transcript");
        }
    };
    let open_worker = |active_turn: &str| {
        let mut view = tui.lock().unwrap();
        assert!(view.subagent_rows().iter().any(|row| {
            row.canonical_path == WORKER && row.active_turn_id.as_deref() == Some(active_turn)
        }));
        view.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
        assert_eq!(view.handle_crossterm(enter_key()), None);
        view.draw().unwrap();
        assert_eq!(view.active_subagent_path(), Some(WORKER));
    };
    let wait_for_tui_running = |expected: Option<String>| {
        let tui = tui.clone();
        async move {
            timeout(Duration::from_secs(5), async {
                loop {
                    let active = tui
                        .lock()
                        .unwrap()
                        .subagent_rows()
                        .iter()
                        .find(|row| row.canonical_path == WORKER)
                        .and_then(|row| row.active_turn_id.clone());
                    if let Some(active) = active {
                        if expected.as_ref().is_none_or(|id| *id == active) {
                            break active;
                        }
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("TUI should observe the running child turn")
        }
    };
    let wait_for_result = |expected: AgentStatus, turn: Option<String>| {
        let control = control.clone();
        async move {
            timeout(Duration::from_secs(5), async {
                loop {
                    let listed = control.list_agents(Some(WORKER)).await.unwrap();
                    if let Some(row) = listed.agents.into_iter().next() {
                        if row.agent_status == expected
                            && row.last_turn_id.is_some()
                            && turn
                                .as_ref()
                                .is_none_or(|id| row.last_turn_id.as_ref() == Some(id))
                        {
                            break row;
                        }
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("expected ended turn from list_agents")
        }
    };
    let submit = |text: &'static str| {
        let tui = tui.clone();
        let term_tx = term_tx.clone();
        async move {
            term_tx
                .send(unprompted_terminal_event(crossterm::event::Event::Paste(
                    text.into(),
                )))
                .unwrap();
            timeout(Duration::from_secs(5), async {
                while tui.lock().unwrap().input.buffer() != text {
                    sleep(Duration::from_millis(5)).await;
                }
                term_tx
                    .send(unprompted_terminal_event(enter_key()))
                    .unwrap();
                while !tui.lock().unwrap().input.is_empty() {
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("Enter should submit and clear the child draft on acknowledgement");
        }
    };

    wait_for_tui_running(Some(initial_turn.clone())).await;
    open_worker(&initial_turn);
    let finish_sample = async {
        timeout(Duration::from_secs(5), accepted.notified())
            .await
            .unwrap();
        assert_eq!(child_probe.captured_requests().len(), 1);
        assert_eq!(tui.lock().unwrap().input.buffer(), STEER);
        release.notify_one();
    };
    tokio::join!(submit(STEER), finish_sample);
    let row = wait_for_result(AgentStatus::Completed, Some(initial_turn.clone())).await;
    assert_eq!(row.truncated, Some(true));
    let tail = row.last_message.unwrap();
    assert!(tail.starts_with("[truncated, keeping last 32 KiB]"));
    assert!(tail.ends_with(TAIL));
    assert!(tail.len() <= 32 * 1024);
    let requests = child_probe.captured_requests();
    assert!(requests[1]
        .items
        .iter()
        .any(|item| matches!(item, ConversationItem::User(user) if user.content == STEER)));

    {
        let mut view = tui.lock().unwrap();
        view.handle_crossterm(crossterm::event::Event::Key(KeyCode::Esc.into()));
        assert!(view.active_subagent_path().is_none());
    }
    wait_for_parent_notice(initial_turn.clone()).await;
    input_tx
        .send(InputEvent::Line("send the model follow-up".into()))
        .unwrap();
    timeout(Duration::from_secs(5), second_started.notified())
        .await
        .unwrap();
    let cancelled_turn = control
        .snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.canonical_path == WORKER)
        .unwrap()
        .active_turn_id
        .unwrap();
    wait_for_tui_running(Some(cancelled_turn.clone())).await;
    let listed = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(result) = root_probe.captured_requests().iter().find_map(|request| {
                request.items.iter().find_map(|item| match item {
                    ConversationItem::ToolResult(result)
                        if result.tool_call_id == "list-worker" =>
                    {
                        Some(result.clone())
                    }
                    _ => None,
                })
            }) {
                break result;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("parent should receive a list_agents tool result");
    assert_eq!(listed.ok, Some(true));
    let model_listing: tools::AgentListResult = serde_json::from_str(&listed.content)
        .expect("the full list_agents result must be valid JSON at the model boundary");
    assert_eq!(model_listing.agents.len(), 1);
    assert_eq!(
        model_listing.agents[0].last_turn_id.as_deref(),
        Some(initial_turn.as_str())
    );
    assert_eq!(model_listing.agents[0].truncated, Some(true));
    assert_eq!(
        model_listing.agents[0].last_message.as_deref(),
        Some(tail.as_str())
    );
    assert_ne!(cancelled_turn, initial_turn);
    let queued = control
        .send_agent_message(
            WORKER,
            "do not auto-run after Ctrl+C".into(),
            tools::AgentMessageMode::Queue,
            None,
            "queue-before-ctrl-c",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    finish_parent.notify_one();
    open_worker(&cancelled_turn);
    term_tx
        .send(unprompted_terminal_event(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        )))
        .unwrap();
    wait_for_result(AgentStatus::Interrupted, Some(cancelled_turn.clone())).await;
    wait_for_parent_notice(cancelled_turn.clone()).await;
    assert_eq!(tui.lock().unwrap().active_subagent_path(), Some(WORKER));
    submit(HUMAN).await;
    let row = wait_for_result(AgentStatus::Completed, None).await;
    assert_ne!(row.last_turn_id.as_deref(), Some(cancelled_turn.as_str()));
    assert_eq!(row.last_message.as_deref(), Some("human finished"));
    let requests = child_probe.captured_requests();
    assert!(requests[3]
        .items
        .iter()
        .any(|item| matches!(item, ConversationItem::User(user) if user.content == HUMAN)));

    {
        let mut view = tui.lock().unwrap();
        view.handle_crossterm(crossterm::event::Event::Key(KeyCode::Esc.into()));
        assert!(view.active_subagent_path().is_none());
    }
    input_tx
        .send(InputEvent::Line("inspect parent notices".into()))
        .unwrap();
    let parent = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(request) = root_probe.captured_requests().into_iter().find(|request| {
                request.items.iter().any(|item| matches!(item, ConversationItem::User(user) if user.content == "inspect parent notices"))
            }) {
                // The first request containing this root prompt has all delivered notices.
                break request;
            }
            sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    let notices: Vec<_> = parent
        .items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(message)
                if message.kind == AgentMessageKind::TurnResult
                    && message.sender_path == WORKER =>
            {
                Some(message)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        notices.len(),
        3,
        "two model turns and the cancelled follow-up"
    );
    assert_eq!(
        notices
            .iter()
            .filter(|msg| msg.turn_id.is_none()
                && msg.status == Some(AgentTurnStatus::Interrupted)
                && msg.body.contains("cancelled")
                && msg.body.contains(&queued.message_id))
            .count(),
        1
    );
    let completed = notices
        .iter()
        .find(|msg| msg.turn_id.as_deref() == Some(initial_turn.as_str()))
        .unwrap();
    assert_eq!(completed.status, Some(AgentTurnStatus::Completed));
    assert!(completed.truncated);
    assert!(completed.body.starts_with("RESULT-START"));
    assert!(completed.body.len() <= 8 * 1024);
    assert!(!completed.body.contains(TAIL));
    assert!(notices.iter().any(
        |msg| msg.turn_id.as_deref() == Some(cancelled_turn.as_str())
            && msg.status == Some(AgentTurnStatus::Interrupted)
    ));
    assert!(!parent.items.iter().any(|item| matches!(item, ConversationItem::User(user) if user.content == STEER || user.content == HUMAN)));

    input_tx.send(InputEvent::Eof).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), ui).await.unwrap().unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_directory_reopens_with_source_only_role_reload() {
    use crossterm::event::{Event, KeyEvent};

    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let home = root.join("home");
    let user = home.join(".tandrio");
    let repo = root.join("workspace");
    let workspace = repo.join("pkg");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let from = user.join("agents/migrator.md");
    let to = workspace.join(".tandrio/agents/migrator.md");
    std::fs::create_dir_all(from.parent().unwrap()).unwrap();
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::write(&from, "---\nname: migrator\ndescription: Identical definition\n---\nPRIVATE_ROLE_INSTRUCTIONS with api_key=fixture-secret\n").unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let handle = AgentHost::new_session(
        workspace,
        test_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring()
            .with_storage(chat::SessionStorageLayout {
                root: root.join("sessions"),
            })
            .with_subagents(true)
            .with_skill_roots(Some(user), Some(home), None)
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();
    let mut runtime = runtime_with_handle(handle);
    let mut view = TuiView::headless_for_test(100, 30);
    let assert_source = |view: &mut TuiView, selected: &str, previous: &str, location: &str| {
        view.draw().unwrap();
        let painted = view.test_backend().to_string();
        assert!(
            painted
                .lines()
                .any(|line| line.contains("migrator") && line.contains(selected)),
            "{painted}"
        );
        for (label, count) in [(selected, "1"), (previous, "0")] {
            assert!(
                painted.lines().any(|line| {
                    line.split_once('│')
                        .and_then(|(_, rest)| rest.split_once('│'))
                        .is_some_and(|(category, _)| category.split_whitespace().eq([label, count]))
                }),
                "expected {label} {count}:\n{painted}"
            );
        }
        assert_eq!(view.handle_crossterm(Event::Paste("migrator".into())), None);
        assert_eq!(view.handle_crossterm(enter_key()), None);
        view.draw().unwrap();
        let details = view.test_backend().to_string();
        assert!(details.contains(location), "{details}");
        assert!(details.contains("Identical definition"), "{details}");
        assert!(!details.contains("PRIVATE_ROLE_INSTRUCTIONS"));
        assert!(!details.contains("fixture-secret"));
        assert_eq!(
            view.handle_crossterm(Event::Key(KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL
            ))),
            None
        );
        assert!(!view.overlay_open(OverlayKind::Agents));
    };
    runtime.handle_line("/agents".into(), &mut view).await;
    assert_source(
        &mut view,
        "User",
        "Project",
        "~/.tandrio/agents/migrator.md",
    );

    std::fs::rename(&from, &to).unwrap();
    runtime.handle_line("/reload".into(), &mut view).await;
    let report = timeout(Duration::from_secs(5), runtime.reload_rx.take().unwrap())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(report.contains("roles ("), "{report}");
    runtime.handle_line("/agents".into(), &mut view).await;
    assert_source(
        &mut view,
        "Project",
        "User",
        "Project · pkg/.tandrio/agents/migrator.md",
    );
    let repo_role = repo.join(".tandrio/agents/migrator.md");
    std::fs::create_dir_all(repo_role.parent().unwrap()).unwrap();
    std::fs::rename(to, repo_role).unwrap();
    runtime.handle_line("/reload".into(), &mut view).await;
    let report = timeout(Duration::from_secs(5), runtime.reload_rx.take().unwrap())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(report.contains("roles ("), "{report}");
    runtime.handle_line("/agents".into(), &mut view).await;
    assert_source(
        &mut view,
        "Project",
        "User",
        "Project · .tandrio/agents/migrator.md",
    );
    runtime.handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn subagent_runtime_coalesces_repeated_submits_for_the_same_draft() {
    let control = Arc::new(MockSubagentControl::new(vec![]));
    let first = control.push_submit_gate();
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "root-repeat-submit".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/root-repeat-submit.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .with_test_agent_control(Arc::clone(&control) as Arc<dyn tools::AgentControl>);
    let mut runtime = runtime_with_handle(handle);
    let mut view = RecordingView::new();
    let submit = |draft_generation| InputEvent::SubagentSubmit {
        root_session_id: "root-repeat-submit".into(),
        session_id: "sid-a".into(),
        agent_path: "/root/a".into(),
        expected_turn_id: Some("turn-1".into()),
        draft_generation,
        submission: crate::ui::Submission {
            text: "one direction".into(),
            image_spans: vec![],
            command_text: "one direction".into(),
        },
    };
    runtime.dispatch_input(submit(1), &mut view).await;
    runtime.dispatch_input(submit(1), &mut view).await;
    runtime.dispatch_input(submit(2), &mut view).await;
    let second = timeout(Duration::from_secs(1), runtime.subagent_submit_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        second.draft_generation, 2,
        "a revised draft remains independently submittable"
    );
    assert_eq!(control.submit_calls.load(Ordering::SeqCst), 2);
    first
        .send(Ok(tools::SubagentUserSubmitOutcome::SteeredTurn {
            turn_id: "turn-1".into(),
        }))
        .unwrap();
}

#[tokio::test]
async fn subagent_review_copy_ignores_host_error_without_assistant_reply() {
    let mut row = test_subagent_snapshot(
        "root",
        "child",
        "/root/a",
        tools::AgentStatus::Errored,
        None,
    );
    row.message = Some("upstream failed".into());
    let control = Arc::new(MockSubagentControl::new(vec![row]));
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = session_event_channel();
    let handle = SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "root".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/root.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
    .with_test_agent_control(control);
    let mut runtime = runtime_with_handle(handle);
    let mut view = TuiView::headless_for_test(100, 24);
    runtime
        .dispatch_input(
            InputEvent::SubagentCopy {
                session_id: "child".into(),
                agent_path: "/root/a".into(),
                last_only: true,
            },
            &mut view,
        )
        .await;
    assert!(!view.overlay_open(OverlayKind::Copy));
    assert!(view.toast.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn effective_permission_mode_renders_default_when_untrusted_and_downgrades_on_barrier_revocation(
) {
    struct MutableTrustSource {
        trust: Mutex<shell::WorkspaceTrust>,
        calls: AtomicUsize,
        resolved: tokio::sync::Notify,
    }

    impl MutableTrustSource {
        fn new(initial: shell::WorkspaceTrust) -> Arc<Self> {
            Arc::new(Self {
                trust: Mutex::new(initial),
                calls: AtomicUsize::new(0),
                resolved: tokio::sync::Notify::new(),
            })
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        async fn wait_for_calls(&self, min_calls: usize) {
            loop {
                let notified = self.resolved.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.call_count() >= min_calls {
                    return;
                }
                notified.await;
            }
        }
    }

    #[async_trait::async_trait]
    impl shell::WorkspaceTrustSource for MutableTrustSource {
        async fn resolve(&self, _workspace: &protocol::WorkspaceIdentity) -> shell::WorkspaceTrust {
            let value = *self.trust.lock().unwrap();
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.resolved.notify_waiters();
            value
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let trust = MutableTrustSource::new(shell::WorkspaceTrust::Untrusted);

    // 1. Startup with `--bypass` flags in an Untrusted workspace renders status bar as `default`,
    //    even while configured bypass flag remains preserved on InteractivePermission.
    let (sampler, _probe) = scripted_handle(vec![]);
    let (permission, asks_rx) = InteractivePermission::pair();
    permission.set_bypass(true);
    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: cwd.join("sessions"),
        })
        .with_permission_mode(shell::PermissionMode::Bypass)
        .with_restore_persisted_permission_mode(false)
        .with_workspace_trust_source(trust.clone())
        .with_sampler_override(sampler);
    let handle = AgentHost::new_session(
        cwd.clone(),
        test_sampler_config(),
        permission.clone(),
        None,
        wiring.clone(),
    )
    .await
    .unwrap();
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = input_event_channel();
    let tui = Arc::new(Mutex::new(TuiView::headless_for_test(100, 30)));
    let ui = {
        let tui = Arc::clone(&tui);
        tokio::spawn(async move {
            let mut view = SharedTuiView(tui);
            run_session_loop_with_factory(
                handle,
                events,
                permission,
                asks_rx,
                input_rx,
                None,
                None,
                test_sampler_config(),
                wiring,
                hanging_factory(Arc::new(AtomicUsize::new(0))),
                &mut view,
            )
            .await
        })
    };

    timeout(Duration::from_secs(2), async {
        loop {
            let text = {
                let mut guard = tui.lock().unwrap();
                let _ = guard.draw();
                guard.test_backend().to_string()
            };
            if text.contains("default") && !text.contains("always-approve") {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("untrusted bypass startup must render effective mode `default`");

    // Mode cycle and /status must preserve effective `default` while untrusted.
    input_tx.send(InputEvent::CyclePermission).unwrap();
    input_tx.send(InputEvent::Line("/status".into())).unwrap();
    // Rendering under the shared lock on every poll can starve the UI
    // task that opens the overlay. Wait for that event before drawing.
    timeout(Duration::from_secs(2), async {
        while !tui.lock().unwrap().overlay_open(OverlayKind::Status) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("/status overlay must open in the untrusted workspace");
    let text = {
        let mut guard = tui.lock().unwrap();
        guard.draw().unwrap();
        guard.test_backend().to_string()
    };
    assert!(
        text.contains("permission") && text.contains("default") && !text.contains("always-approve"),
        "/status in untrusted workspace must show effective permission default: {text}"
    );

    // 2. Now test mid-flight barrier revocation: start Trusted in `--bypass`, hold file lock so tool_calls
    //    pauses after preflight, revoke trust to Untrusted, release lock -> real TuiView status bar
    //    must update to `default` and once-only card must omit `a` and reject `a`!
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let _ = timeout(Duration::from_secs(2), ui).await.unwrap();

    trust
        .trust
        .lock()
        .unwrap()
        .clone_from(&shell::WorkspaceTrust::Trusted);
    let target_file = cwd.join("barrier.txt");
    let (sampler2, _probe2) = scripted_handle(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: "call-barrier".into(),
                    name: "write_file".into(),
                    arguments: serde_json::json!({
                        "file_path": target_file.to_string_lossy(),
                        "content": "barrier-content",
                    })
                    .to_string(),
                }],
            ),
        }]),
        completed_text("done"),
    ]);
    let (perm2, asks_rx2) = InteractivePermission::pair();
    perm2.set_bypass(true);
    let wiring2 = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: cwd.join("sessions2"),
        })
        .with_permission_mode(shell::PermissionMode::Bypass)
        .with_restore_persisted_permission_mode(false)
        .with_workspace_trust_source(trust.clone())
        .with_sampler_override(sampler2);
    let handle2 = AgentHost::new_session(
        cwd.clone(),
        test_sampler_config(),
        perm2.clone(),
        None,
        wiring2.clone(),
    )
    .await
    .unwrap();
    let bridge2 = handle2.tool_bridge().unwrap();
    let held_lock = bridge2
        .file_op_lock()
        .reserve_write_path(&target_file.to_string_lossy())
        .wait()
        .await;
    let events2 = handle2.subscribe().unwrap();
    let (input_tx2, input_rx2) = input_event_channel();
    let perm2_input = Arc::clone(&perm2);
    let tui2 = Arc::new(Mutex::new(TuiView::headless_for_test(100, 30)));
    let ui2 = {
        let tui2 = Arc::clone(&tui2);
        tokio::spawn(async move {
            let mut view = SharedTuiView(tui2);
            run_session_loop_with_factory(
                handle2,
                events2,
                perm2,
                asks_rx2,
                input_rx2,
                None,
                None,
                test_sampler_config(),
                wiring2,
                hanging_factory(Arc::new(AtomicUsize::new(0))),
                &mut view,
            )
            .await
        })
    };

    timeout(Duration::from_secs(2), async {
        loop {
            let text = {
                let mut guard = tui2.lock().unwrap();
                let _ = guard.draw();
                guard.test_backend().to_string()
            };
            if text.contains("always-approve") {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("trusted bypass startup must render always-approve");

    // Ensure startup trust resolution has settled before capturing pre-prompt count.
    let calls_before_go = trust.call_count();
    input_tx2.send(InputEvent::Line("go".into())).unwrap();

    // Wait deterministically until preflight has resolved trust under `Trusted` AND the tool call
    // has entered `WaitingForExecution` behind `held_lock`.
    timeout(Duration::from_secs(3), async {
        while !tui2
            .lock()
            .unwrap()
            .has_waiting_for_execution_call("call-barrier")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("call-barrier must finish preflight and wait on held execution lock");
    timeout(
        Duration::from_secs(3),
        trust.wait_for_calls(calls_before_go + 1),
    )
    .await
    .expect("preflight must resolve workspace trust before WaitingForExecution");
    assert!(
        tui2.lock().unwrap().permission.is_none(),
        "trusted preflight must pass without prompting before trust revocation"
    );

    let calls_at_barrier = trust.call_count();
    *trust.trust.lock().unwrap() = shell::WorkspaceTrust::Untrusted;
    drop(held_lock);

    // Real TuiView must now show `default` on status line AND present a once-only card omitting `a`!
    timeout(
        Duration::from_secs(3),
        trust.wait_for_calls(calls_at_barrier + 1),
    )
    .await
    .expect("post-lock trust check must re-resolve workspace trust after barrier release");
    timeout(Duration::from_secs(3), async {
        loop {
            let (rendered, is_once) = {
                let mut guard = tui2.lock().unwrap();
                let _ = guard.draw();
                let rendered = guard.test_backend().to_string();
                let is_once = guard
                    .permission
                    .as_ref()
                    .is_some_and(|card| card.requirement == tools::PermissionRequirement::Once);
                (rendered, is_once)
            };
            if is_once
                && rendered.contains("default")
                && !rendered.contains("Allow for session")
                && !rendered.contains("Allow for this session")
                && !rendered.contains("a allow for session")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("revoked trust after barrier must update TuiView status bar and once card");

    // Pressing `a` on the once-only card must be rejected (card stays open), then `y` confirms once.
    input_tx2.send(perm2_input.capture_line("a")).unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        tui2.lock().unwrap().permission.is_some(),
        "`a` must not resolve a once-only untrusted workspace card"
    );
    input_tx2.send(perm2_input.capture_line("y")).unwrap();
    timeout(Duration::from_secs(3), async {
        while !target_file.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("`y` once confirmation should allow single execution");

    input_tx2.send(InputEvent::Line("/exit".into())).unwrap();
    let _ = timeout(Duration::from_secs(2), ui2).await.unwrap();
}

#[test]
fn effective_permission_mode_tracks_parent_child_switches_and_rejects_mismatched_workspace_events()
{
    let dir_parent = tempfile::tempdir().unwrap();
    let dir_child = tempfile::tempdir().unwrap();
    let ws_parent =
        protocol::WorkspaceIdentity::new("native".into(), dir_parent.path().to_path_buf(), vec![])
            .unwrap();
    let ws_child =
        protocol::WorkspaceIdentity::new("native".into(), dir_child.path().to_path_buf(), vec![])
            .unwrap();
    let ws_stale =
        protocol::WorkspaceIdentity::new("native".into(), dir_child.path().join("other"), vec![])
            .unwrap();

    let mut view = TuiView::headless_for_test(100, 30);
    view.bind_permission_session("root-1", Some(&ws_parent));
    view.set_permission_mode(true, false, false);

    // Mismatched workspace event targeting root-1 with `ws_stale` must be ignored.
    view.apply_event(&SessionEvent::EffectivePermissionModeChanged {
        executor_session_id: "root-1".into(),
        workspace: Some(ws_stale.clone()),
        configured_mode: shell::PermissionMode::Default,
        effective_mode: shell::PermissionMode::Default,
        trust: shell::WorkspaceTrust::Untrusted,
    });
    view.draw().unwrap();
    assert!(
        view.test_backend().to_string().contains("always-approve"),
        "stale workspace-mismatched event must not overwrite root mode"
    );

    // Register subagent child in snapshot and mirror its EffectivePermissionModeChanged event (`Untrusted` -> Default).
    view.set_subagents(&[test_subagent_snapshot(
        "root-1",
        "child-1",
        "/root/worker",
        tools::AgentStatus::Running,
        None,
    )]);
    let child_corr = shell::AgentEventCorrelation {
        root_session_id: "root-1".into(),
        parent_session_id: Some("root-1".into()),
        session_id: "child-1".into(),
        agent_path: "/root/worker".into(),
        turn_id: None,
        tool_call_id: None,
    };
    view.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "child-1".into(),
        correlation: child_corr.clone(),
        event: Box::new(SessionEvent::EffectivePermissionModeChanged {
            executor_session_id: "child-1".into(),
            workspace: Some(ws_child),
            configured_mode: shell::PermissionMode::Bypass,
            effective_mode: shell::PermissionMode::Default,
            trust: shell::WorkspaceTrust::Untrusted,
        }),
    });
    // Mismatched workspace event targeting child-1 must also be rejected.
    view.apply_event(&SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "child-1".into(),
        correlation: child_corr,
        event: Box::new(SessionEvent::EffectivePermissionModeChanged {
            executor_session_id: "child-1".into(),
            workspace: Some(ws_stale),
            configured_mode: shell::PermissionMode::Bypass,
            effective_mode: shell::PermissionMode::Bypass,
            trust: shell::WorkspaceTrust::Trusted,
        }),
    });

    // Switching into child view must switch active permission mode to child's effective mode (`default`).
    view.open_live_subagent("/root/worker".into());
    view.draw().unwrap();
    let child_painted = view.test_backend().to_string();
    assert_eq!(
        view.permission_mode_flags(),
        (false, false, false),
        "opening untrusted child view must clear parent bypass flags to default"
    );
    assert!(
        !child_painted.contains("always-approve"),
        "opening untrusted child view must not render parent `always-approve`: {child_painted}"
    );

    // Closing child view back to parent must restore parent's effective mode (`always-approve`).
    view.close_subagent_view();
    view.draw().unwrap();
    let root_painted = view.test_backend().to_string();
    assert_eq!(view.permission_mode_flags(), (true, false, false));
    assert!(
        root_painted.contains("always-approve"),
        "returning to trusted parent view must restore parent's effective mode: {root_painted}"
    );
}

#[tokio::test]
async fn guidance_denial_dispatches_next_turn_in_same_session_ahead_of_queued_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let target = cwd.join("note.txt");
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let write_call = tool_call(
        "call-write",
        "write_file",
        &serde_json::json!({
            "file_path": target.to_string_lossy(),
            "content": "blocked"
        })
        .to_string(),
    );
    let (sampler, probe) = scripted_handle(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("", vec![write_call]),
        }]),
        completed_text("followed guidance"),
        completed_text("handled queued"),
    ]);
    let (perm, mut asks_rx) = InteractivePermission::pair();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        perm.scoped_for_session(),
        test_wiring(),
    );
    let mut events = handle.subscribe().unwrap();
    let _first = handle.submit_prompt("initial request".into()).unwrap();

    let ask = timeout(Duration::from_secs(2), asks_rx.recv())
        .await
        .expect("permission ask arrives")
        .expect("ask channel open");
    assert!(
        ask.has_active_turn(),
        "active model turn ask must expose c eligibility"
    );

    // Enqueue another normal user prompt before answering the permission ask with guidance.
    let queued_reply = handle.submit_prompt("queued follow-up".into()).unwrap();
    assert!(ask.respond_with_guidance("skip writing and summarize instead".into()));

    let first_outcome = timeout(Duration::from_secs(3), async {
        while let Some(ev) = events.recv().await {
            if let SessionEvent::TurnEnded { outcome, .. } = ev {
                return outcome;
            }
        }
        panic!("event stream ended");
    })
    .await
    .expect("first turn ended");
    assert!(matches!(first_outcome, TurnOutcome::PermissionDenied));

    let queued_outcome = timeout(Duration::from_secs(3), queued_reply.completion)
        .await
        .expect("queued prompt completed")
        .expect("queued reply");
    assert!(matches!(queued_outcome, TurnOutcome::Completed { .. }));
    assert!(!target.exists(), "denied write_file must not execute");

    let recorded = probe.requests.lock().unwrap();
    assert!(
        recorded.len() >= 3,
        "expected initial, guidance, and queued turns: {}",
        recorded.len()
    );
    let has_guidance_second = recorded[1].items.iter().any(|item| {
        matches!(item, ConversationItem::User(u) if u.content == "skip writing and summarize instead" && !u.interjection)
    }) && !recorded[1].items.iter().any(|item| {
        matches!(item, ConversationItem::User(u) if u.content == "queued follow-up")
    });
    assert!(
        has_guidance_second,
        "guidance must run before queued prompt: {:?}",
        recorded[1].items
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interactive_and_scoped_child_permission_guidance_continues_from_parent_view_and_isolates_grants(
) {
    use std::collections::VecDeque;

    struct ToggleTrustSource {
        trust: Mutex<shell::WorkspaceTrust>,
    }

    #[async_trait::async_trait]
    impl shell::WorkspaceTrustSource for ToggleTrustSource {
        async fn resolve(&self, _ws: &protocol::WorkspaceIdentity) -> shell::WorkspaceTrust {
            *self.trust.lock().unwrap()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let policy = tools::SessionPolicy {
        writable_roots: vec![cwd.clone()],
        ..Default::default()
    };

    struct NoopResolver;

    #[async_trait::async_trait]
    impl shell::ChildConfigResolver for NoopResolver {
        async fn resolve(
            &self,
            _saved: &shell::PersistedChildConfig,
        ) -> Result<shell::ChildSessionConfig, shell::ReloadConfigError> {
            Err(shell::ReloadConfigError::SourceMissing)
        }
    }

    let trust_source = Arc::new(ToggleTrustSource {
        trust: Mutex::new(shell::WorkspaceTrust::Trusted),
    });

    let route = shell::RouteSnapshot {
        route_name: "test".into(),
        model_id: "gpt-5".into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "http://127.0.0.1:1".into(),
            api_key: Some("test-key".into()),
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::Bearer,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "gpt-5".into(),
            context_window: 64_000,
            max_completion_tokens: 4_096,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            parallel_tool_calls: Some(true),
            parallel_tool_calls_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
        },
        parallel_tool_calls: Some(true),
        reasoning: false,
        startup_thinking: None,
        thinking_map: std::collections::BTreeMap::new(),
    };
    let origin_provider = shell::ProviderOrigin {
        config_ref: shell::ConfigRef {
            source: shell::ConfigSourceRef::Builtin {
                name: "test".into(),
                version: "1".into(),
            },
            selector: "test".into(),
            revision: "builtin-v1".into(),
        },
        credential_refs: vec![shell::CredentialRef::Env {
            name: "TEST_API_KEY".into(),
        }],
    };
    let mut origins = shell::SubagentOrigins::default();
    origins.providers.insert("test".into(), origin_provider);

    let child_scripts = Arc::new(Mutex::new(VecDeque::from([
        // 1. worker: standard write -> c -> untrusted once write -> c -> completed
        vec![
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![tool_call(
                        "w1",
                        "write_file",
                        &serde_json::json!({ "file_path": "child_a.txt", "content": "a" })
                            .to_string(),
                    )],
                ),
            }]),
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![tool_call(
                        "w2",
                        "write_file",
                        &serde_json::json!({ "file_path": "child_b.txt", "content": "b" })
                            .to_string(),
                    )],
                ),
            }]),
            completed_text("TANDRIO_CHILD_GUIDED_DONE"),
        ],
        // 2. iso_a: two writes to iso.txt -> AllowSession grants only iso_a
        vec![
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![tool_call(
                        "ia-1",
                        "write_file",
                        &serde_json::json!({ "file_path": "iso.txt", "content": "a1" }).to_string(),
                    )],
                ),
            }]),
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![tool_call(
                        "ia-2",
                        "write_file",
                        &serde_json::json!({ "file_path": "iso.txt", "content": "a2" }).to_string(),
                    )],
                ),
            }]),
            completed_text("ISO_A_DONE"),
        ],
        // 3. iso_b: must prompt separately
        vec![
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![tool_call(
                        "ib-1",
                        "write_file",
                        &serde_json::json!({ "file_path": "iso.txt", "content": "b1" }).to_string(),
                    )],
                ),
            }]),
            completed_text("ISO_B_DONE"),
        ],
        // 4. stale_a: write stale.txt -> interrupted before respond_standard(AllowSession)
        vec![
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![tool_call(
                        "sa-1",
                        "write_file",
                        &serde_json::json!({ "file_path": "stale.txt", "content": "s1" })
                            .to_string(),
                    )],
                ),
            }]),
            completed_text("STALE_DONE"),
        ],
    ])));

    let spawn_resp = |id: &str, task_name: &str, msg: &str| {
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![tool_call(
                    id,
                    "spawn_agent",
                    &serde_json::json!({
                        "task_name": task_name,
                        "message": msg,
                        "agent_type": "default",
                        "fork_turns": "none"
                    })
                    .to_string(),
                )],
            ),
        }])
    };
    let (root_sampler, _root_probe) = scripted_handle(vec![
        spawn_resp("sp-w", "worker", "guided task"),
        completed_text("worker-spawned"),
        completed_text("root-drained"),
        spawn_resp("sp-ia", "iso_a", "iso a"),
        completed_text("iso-a-spawned"),
        spawn_resp("sp-ib", "iso_b", "iso b"),
        completed_text("iso-b-spawned"),
        spawn_resp("sp-sa", "stale_a", "stale a"),
        completed_text("stale-a-spawned"),
    ]);
    let (interactive_perm, mut asks_rx) = InteractivePermission::pair();
    let scoped_root_perm = interactive_perm.scoped_for_session();

    let scripts_for_factory = Arc::clone(&child_scripts);
    let wiring = test_wiring()
        .with_active_route(route.clone())
        .with_route_catalog(vec![route], protocol::ThinkingLevel::Medium)
        .with_subagent_origins(origins)
        .with_role_catalog(agent::RoleCatalog::builtin())
        .with_policy(policy)
        .with_storage(chat::SessionStorageLayout {
            root: cwd.join("sessions"),
        })
        .with_child_config_resolver(Arc::new(NoopResolver))
        .with_workspace_trust_source(
            Arc::clone(&trust_source) as Arc<dyn shell::WorkspaceTrustSource>
        )
        .with_child_sampler_factory(move |cfg| {
            let batch = scripts_for_factory
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| vec![completed_text("fallback")]);
            let (sampler, _) = sampler::scripted_handle_with_limits(
                batch,
                cfg.route.endpoint.context_window,
                cfg.route.endpoint.max_completion_tokens,
            );
            sampler
        })
        .with_sampler_override(root_sampler);

    let root_handle = AgentHost::new_session(
        cwd.clone(),
        test_sampler_config(),
        Arc::clone(&scoped_root_perm),
        None,
        wiring,
    )
    .await
    .unwrap();
    let ctrl = root_handle.agent_control().unwrap();

    // 1. Root spawns child worker; UI stays on parent view while child emits standard ask then Once ask.
    let spawn_w = root_handle.submit_prompt("spawn worker".into()).unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(5), spawn_w.completion)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));
    let worker_sid = ctrl
        .snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.canonical_path == "/root/worker")
        .expect("worker snapshot")
        .session_id;

    let ask1 = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .expect("child standard ask")
        .unwrap();
    assert!(ask1.is_child_ask());
    assert!(!ask1.is_once());
    assert!(ask1.has_active_turn());
    assert_eq!(ask1.source_agent_path(), Some("/root/worker"));
    assert_eq!(ask1.source_session_id(), Some(worker_sid.as_str()));
    assert!(!ask1.matches_session(&root_handle.session_id(), None));

    *trust_source.trust.lock().unwrap() = shell::WorkspaceTrust::Untrusted;
    assert!(ask1.respond_with_guidance("avoid child_a.txt; write child_b.txt".into()));

    // Parent must NOT receive any early PermissionDenied TurnResult while child runs guidance.
    sleep(Duration::from_millis(60)).await;
    let early_items = root_handle.items().await.unwrap();
    assert!(
        !early_items.iter().any(|item| matches!(
            item,
            ConversationItem::AgentMessage(m)
                if m.kind == protocol::AgentMessageKind::TurnResult && m.sender_path == "/root/worker"
        )),
        "parent must not receive early PermissionDenied TurnResult: {early_items:?}"
    );

    let ask2 = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .expect("child untrusted Once ask")
        .unwrap();
    assert!(ask2.is_child_ask());
    assert!(ask2.is_once());
    assert!(ask2.has_active_turn());
    assert_eq!(ask2.source_agent_path(), Some("/root/worker"));
    assert!(ask2.respond_with_guidance("do not write; summarize instead".into()));

    timeout(Duration::from_secs(5), async {
        loop {
            let snaps = ctrl.snapshots().await.unwrap();
            if snaps.iter().any(|s| {
                s.canonical_path == "/root/worker" && s.status == tools::AgentStatus::Completed
            }) {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("child worker completes guidance turn");

    let drained = root_handle
        .submit_prompt("drain worker result".into())
        .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(5), drained.completion)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));
    let root_items = root_handle.items().await.unwrap();
    let worker_results: Vec<String> = root_items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(m)
                if m.sender_path == "/root/worker"
                    && m.kind == protocol::AgentMessageKind::TurnResult =>
            {
                Some(m.body.clone())
            }
            _ => None,
        })
        .collect();
    assert!(
        worker_results
            .iter()
            .any(|b| b.contains("TANDRIO_CHILD_GUIDED_DONE")),
        "parent must receive final guided completion: {worker_results:?}"
    );
    assert!(
        !worker_results
            .iter()
            .any(|b| b.to_ascii_lowercase().contains("permission")),
        "parent must not receive premature PermissionDenied failure: {worker_results:?}"
    );

    // 2. Normal `a` (AllowSession) writes grant ONLY to child `/root/iso_a` (not root or sibling `/root/iso_b`).
    *trust_source.trust.lock().unwrap() = shell::WorkspaceTrust::Trusted;
    let spawn_ia = root_handle.submit_prompt("spawn iso_a".into()).unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(5), spawn_ia.completion)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));
    let ask_iso_a = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ask_iso_a.source_agent_path(), Some("/root/iso_a"));
    assert_eq!(
        ask_iso_a.respond_standard(PermissionDecision::AllowSession),
        Ok(())
    );
    timeout(Duration::from_secs(5), async {
        loop {
            let snaps = ctrl.snapshots().await.unwrap();
            if snaps.iter().any(|s| {
                s.canonical_path == "/root/iso_a" && s.status == tools::AgentStatus::Completed
            }) {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("iso_a completed using isolated child AllowSession grant");
    assert_eq!(std::fs::read_to_string(cwd.join("iso.txt")).unwrap(), "a2");
    std::fs::remove_file(cwd.join("iso.txt")).unwrap();

    let iso_grant = PermissionGrant::Path {
        tool: "write_file".into(),
        path: cwd.join("iso.txt").to_string_lossy().into_owned(),
    };
    assert!(!interactive_perm.is_granted(&iso_grant));
    assert!(!scoped_root_perm.is_granted(&iso_grant));

    let spawn_ib = root_handle.submit_prompt("spawn iso_b".into()).unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(5), spawn_ib.completion)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));
    let ask_iso_b = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ask_iso_b.source_agent_path(), Some("/root/iso_b"));
    assert_eq!(ask_iso_b.respond_standard(PermissionDecision::Deny), Ok(()));

    // 3. Stale `a` (AllowSession sent AFTER child interrupt) fails cleanly and writes zero grants.
    let spawn_sa = root_handle.submit_prompt("spawn stale_a".into()).unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(5), spawn_sa.completion)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));
    let ask_stale = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ask_stale.source_agent_path(), Some("/root/stale_a"));
    ctrl.cancel_agent("/root/stale_a").await.unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let snaps = ctrl.snapshots().await.unwrap();
            if snaps.iter().any(|s| {
                s.canonical_path == "/root/stale_a" && s.status == tools::AgentStatus::Interrupted
            }) {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stale_a interrupted");
    assert_eq!(
        ask_stale.respond_standard(PermissionDecision::AllowSession),
        Err(PermissionDecision::AllowSession)
    );
    let stale_grant = PermissionGrant::Path {
        tool: "write_file".into(),
        path: cwd.join("stale.txt").to_string_lossy().into_owned(),
    };
    assert!(!interactive_perm.is_granted(&stale_grant));
    assert!(!scoped_root_perm.is_granted(&stale_grant));

    root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test]
async fn permission_w_does_not_enable_bypass_and_guidance_c_edits_and_runs_ahead_of_queue() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let target = cwd.join("blocked.txt");
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let write_call = tool_call(
        "call-write-w",
        "write_file",
        &serde_json::json!({
            "file_path": target.to_string_lossy(),
            "content": "should-not-write"
        })
        .to_string(),
    );
    let (sampler, probe) = scripted_handle(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("", vec![write_call]),
        }]),
        completed_text("followed c guidance"),
        completed_text("ran queued prompt"),
    ]);
    let (perm, mut asks_rx) = InteractivePermission::pair();
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        perm.scoped_for_session(),
        test_wiring(),
    );
    let mut rt = test_runtime();
    rt.permission = perm.clone();
    let mut view = TuiView::headless_for_test(90, 24);

    let mut events = handle.subscribe().unwrap();
    let _first = handle
        .submit_prompt("initial write request".into())
        .unwrap();

    let ask = timeout(Duration::from_secs(2), asks_rx.recv())
        .await
        .expect("permission ask arrives")
        .expect("ask open");
    let pid = ask.prompt_id;
    crate::session_ui::queue_permission_ask(&mut rt, &mut view, ask);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);

    // Enqueue queued follow-up prompt before rejecting with guidance.
    let queued_reply = handle
        .submit_prompt("queued prompt after c".into())
        .unwrap();

    // `w` / `W` must NOT approve or turn on bypass.
    rt.dispatch_input(perm.capture_line("w"), &mut view).await;
    rt.dispatch_input(perm.capture_line("W"), &mut view).await;
    assert!(!perm.bypass());
    assert_eq!(rt.active_ask.as_ref().map(|a| a.prompt_id), Some(pid));

    // Press `c` to enter guidance editor, then submit guidance text.
    let enter_c = view
        .handle_crossterm(crate::tui::test_support::key('c'))
        .expect("c enters guidance");
    rt.dispatch_input(enter_c, &mut view).await;
    view.draw().unwrap();
    assert!(view.test_backend().to_string().contains("Esc back"));

    for ch in "use summary only".chars() {
        assert!(view
            .handle_crossterm(crate::tui::test_support::key(ch))
            .is_none());
    }
    let submit = view
        .handle_crossterm(crate::tui::test_support::key_enter())
        .expect("Enter submits non-blank guidance");
    rt.dispatch_input(submit, &mut view).await;

    let first_outcome = timeout(Duration::from_secs(3), async {
        while let Some(ev) = events.recv().await {
            if let SessionEvent::TurnEnded { outcome, .. } = ev {
                return outcome;
            }
        }
        panic!("event stream ended");
    })
    .await
    .expect("first turn ended");
    assert!(matches!(first_outcome, TurnOutcome::PermissionDenied));

    let queued_outcome = timeout(Duration::from_secs(3), queued_reply.completion)
        .await
        .expect("queued prompt completed")
        .expect("queued reply");
    assert!(matches!(queued_outcome, TurnOutcome::Completed { .. }));
    assert!(!target.exists());

    let recorded = probe.requests.lock().unwrap();
    assert!(recorded.len() >= 3);
    assert!(recorded[1].items.iter().any(|item| {
        matches!(item, ConversationItem::User(u) if u.content == "use summary only" && !u.interjection)
    }));
    assert!(recorded[2].items.iter().any(|item| {
        matches!(item, ConversationItem::User(u) if u.content == "queued prompt after c")
    }));
}

#[tokio::test]
async fn permission_path_and_command_grants_scope_strictly_and_stale_actions_drop() {
    use crate::session_ui::queue_permission_ask;
    use crate::ui::PermissionAction;

    let (permission, mut asks_rx) = InteractivePermission::pair();
    let (handle, workspace) = spawn_scripted(
        vec![
            completed_with_calls(
                "",
                vec![
                    tool_call(
                        "w1",
                        "write_file",
                        r#"{"file_path":"a.rs","content":"one"}"#,
                    ),
                    tool_call(
                        "w2",
                        "write_file",
                        r#"{"file_path":"a.rs","content":"two"}"#,
                    ),
                    tool_call(
                        "w3",
                        "write_file",
                        r#"{"file_path":"b.rs","content":"three"}"#,
                    ),
                ],
            ),
            completed_with_calls(
                "",
                vec![tool_call(
                    "e1",
                    "edit_file",
                    r#"{"file_path":"a.rs","old_string":"two","new_string":"three"}"#,
                )],
            ),
            completed_text("edit done"),
            completed_with_calls(
                "",
                vec![
                    tool_call("b1", "bash", r#"{"command":"echo first"}"#),
                    tool_call("b2", "bash", r#"{"command":"echo first"}"#),
                    tool_call("b3", "bash", r#"{"command":"echo second"}"#),
                ],
            ),
            completed_text("all scoped tools complete"),
        ],
        permission.clone(),
    )
    .await;
    let cwd = workspace.path();

    let mut rt = runtime_with_handle(handle);
    rt.permission = permission.clone();
    let mut view = TuiView::headless_for_test(90, 24);
    let turn1 = rt.handle.submit_prompt("write files".into()).unwrap();

    // 1. write_file a.rs -> allow for this session via `a`.
    let ask_w1 = timeout(Duration::from_secs(3), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let stale_id = ask_w1.prompt_id;
    assert_eq!(ask_w1.name, "write_file");
    queue_permission_ask(&mut rt, &mut view, ask_w1);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    assert!(
        !view
            .test_backend()
            .to_string()
            .contains("Session approval:"),
        "write_file a.rs already clearly shows its target:\n{}",
        view.test_backend()
    );
    let act_a = view
        .handle_crossterm(crate::tui::test_support::key('a'))
        .expect("a emits AllowSession");
    rt.dispatch_input(act_a, &mut view).await;

    // w2 (write_file a.rs) must reuse the session grant without prompting; next ask MUST be w3 (write_file b.rs).
    let ask_w3 = timeout(Duration::from_secs(3), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ask_w3.name, "write_file");
    assert!(
        ask_w3.summary.contains("b.rs"),
        "expected b.rs, got {}",
        ask_w3.summary
    );
    queue_permission_ask(&mut rt, &mut view, ask_w3);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    let act_deny_w3 = view
        .handle_crossterm(crate::tui::test_support::key('n'))
        .expect("n emits Deny");
    rt.dispatch_input(act_deny_w3, &mut view).await;
    assert!(matches!(
        timeout(Duration::from_secs(3), turn1.completion)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::PermissionDenied
    ));

    // 2. e1 (edit_file a.rs) must still prompt because tool differs from write_file.
    let turn2 = rt.handle.submit_prompt("edit a.rs".into()).unwrap();
    let ask_e1 = timeout(Duration::from_secs(3), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ask_e1.name, "edit_file");
    queue_permission_ask(&mut rt, &mut view, ask_e1);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    let act_y_e1 = view
        .handle_crossterm(crate::tui::test_support::key('y'))
        .expect("y emits AllowOnce");
    rt.dispatch_input(act_y_e1, &mut view).await;
    assert!(matches!(
        timeout(Duration::from_secs(3), turn2.completion)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));

    // 3. b1 (bash `echo first`) -> allow for this session via `a`.
    let turn3 = rt.handle.submit_prompt("run bash commands".into()).unwrap();
    let ask_b1 = timeout(Duration::from_secs(3), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ask_b1.name, "bash");
    assert!(ask_b1.summary.contains("echo first"));
    queue_permission_ask(&mut rt, &mut view, ask_b1);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    let act_a_b1 = view
        .handle_crossterm(crate::tui::test_support::key('a'))
        .expect("a emits AllowSession");
    rt.dispatch_input(act_a_b1, &mut view).await;

    // b2 (`echo first`) must auto-run without prompt; next prompt MUST be b3 (`echo second`).
    let ask_b3 = timeout(Duration::from_secs(3), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ask_b3.name, "bash");
    assert!(ask_b3.summary.contains("echo second"));
    let p_b3 = ask_b3.prompt_id;
    queue_permission_ask(&mut rt, &mut view, ask_b3);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);

    // Stale PermissionActions for an old prompt_id must not grant b3 or open guidance editor.
    for action in [
        PermissionAction::AllowSession,
        PermissionAction::EditGuidance,
        PermissionAction::SubmitGuidance("hijack".into()),
    ] {
        rt.dispatch_input(
            InputEvent::PermissionAction {
                prompt_id: stale_id,
                action,
            },
            &mut view,
        )
        .await;
    }
    assert_eq!(rt.active_ask.as_ref().map(|a| a.prompt_id), Some(p_b3));
    assert!(!permission.is_granted(&PermissionGrant::Command {
        command: "echo second".into()
    }));
    view.draw().unwrap();
    assert!(view.test_backend().to_string().contains("Esc deny"));

    let act_y_b3 = view
        .handle_crossterm(crate::tui::test_support::key('y'))
        .expect("y allows b3 once");
    rt.dispatch_input(act_y_b3, &mut view).await;

    let outcome = timeout(Duration::from_secs(3), turn3.completion)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    assert_eq!(std::fs::read_to_string(cwd.join("a.rs")).unwrap(), "three");
    assert!(!cwd.join("b.rs").exists());
}

#[tokio::test]
async fn legacy_terminal_guidance_typing_bypasses_and_does_not_poison_shortcuts() {
    use crate::session_ui::queue_permission_ask;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use tools::{ApprovalReply, PermissionGrant, PermissionHandle, PermissionPreview};

    let press = |code: KeyCode| {
        Event::Key(KeyEvent::new_with_kind(
            code,
            KeyModifiers::NONE,
            KeyEventKind::Press,
        ))
    };

    let (permission, mut asks) = InteractivePermission::pair();
    let mut rt = test_runtime();
    rt.permission = permission.clone();
    let mut view = TuiView::headless_for_test(90, 24);
    let mut terminal = TerminalEventCapture::default();

    let owner = protocol::ExecutionOwner {
        session_id: "root".into(),
        turn_id: Some("turn-guidance-capture".into()),
        executor_id: Some("root".into()),
    };
    let make_preview = |id: &str, cmd: &str| {
        let mut preview = PermissionPreview::new(id, cmd);
        preview.execution_owner = Some(owner.clone());
        preview
    };

    // Card 0: bind `'y'` without any KeyEventKind::Release (legacy terminal behavior).
    let req0 = tokio::spawn({
        let perm = permission.clone();
        let preview = make_preview("c0", "echo zero");
        async move {
            perm.request_preview_reply(
                "bash",
                &preview,
                Some(PermissionGrant::Command {
                    command: "echo zero".into(),
                }),
            )
            .await
        }
    });
    let ask0 = timeout(Duration::from_secs(2), asks.recv())
        .await
        .unwrap()
        .unwrap();
    let p0 = ask0.prompt_id;
    queue_permission_ask(&mut rt, &mut view, ask0);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    let ev0 = terminal
        .capture_with_guidance(press(KeyCode::Char('y')), Some(p0), false)
        .route(&rt, &mut view)
        .expect("y resolves p0");
    rt.dispatch_input(ev0, &mut view).await;
    assert_eq!(
        req0.await.unwrap(),
        ApprovalReply::Decision(PermissionDecision::Allow)
    );

    // Card 0b: bind `Enter` and `Esc` without any KeyEventKind::Release.
    let req0b = tokio::spawn({
        let perm = permission.clone();
        let preview = make_preview("c0b", "echo zerob");
        async move {
            perm.request_preview_reply(
                "bash",
                &preview,
                Some(PermissionGrant::Command {
                    command: "echo zerob".into(),
                }),
            )
            .await
        }
    });
    let ask0b = timeout(Duration::from_secs(2), asks.recv())
        .await
        .unwrap()
        .unwrap();
    let p0b = ask0b.prompt_id;
    queue_permission_ask(&mut rt, &mut view, ask0b);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    let ev0b = terminal
        .capture_with_guidance(press(KeyCode::Enter), Some(p0b), false)
        .route(&rt, &mut view)
        .expect("Enter resolves p0b");
    rt.dispatch_input(ev0b, &mut view).await;
    assert_eq!(
        req0b.await.unwrap(),
        ApprovalReply::Decision(PermissionDecision::Allow)
    );

    // Card 0c: bind `Esc` without any KeyEventKind::Release.
    let req0c = tokio::spawn({
        let perm = permission.clone();
        let preview = make_preview("c0c", "echo zeroc");
        async move {
            perm.request_preview_reply(
                "bash",
                &preview,
                Some(PermissionGrant::Command {
                    command: "echo zeroc".into(),
                }),
            )
            .await
        }
    });
    let ask0c = timeout(Duration::from_secs(2), asks.recv())
        .await
        .unwrap()
        .unwrap();
    let p0c = ask0c.prompt_id;
    queue_permission_ask(&mut rt, &mut view, ask0c);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    let ev0c = terminal
        .capture_with_guidance(press(KeyCode::Esc), Some(p0c), false)
        .route(&rt, &mut view)
        .expect("Esc denies p0c");
    rt.dispatch_input(ev0c, &mut view).await;
    assert_eq!(
        req0c.await.unwrap(),
        ApprovalReply::Decision(PermissionDecision::Deny)
    );

    // Card 1: enter guidance via `'c'` and type `'y'`, `'a'`, `'c'`, `'n'`, `'w'`, `'1'` + Enter.
    let req1 = tokio::spawn({
        let perm = permission.clone();
        let preview = make_preview("c1", "echo one");
        async move {
            perm.request_preview_reply(
                "bash",
                &preview,
                Some(PermissionGrant::Command {
                    command: "echo one".into(),
                }),
            )
            .await
        }
    });
    let ask1 = timeout(Duration::from_secs(2), asks.recv())
        .await
        .unwrap()
        .unwrap();
    let p1 = ask1.prompt_id;
    queue_permission_ask(&mut rt, &mut view, ask1);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    let open_guidance = terminal
        .capture_with_guidance(
            press(KeyCode::Char('c')),
            Some(p1),
            permission.guidance_prompt() == Some(p1),
        )
        .route(&rt, &mut view)
        .expect("c opens guidance on p1");
    rt.dispatch_input(open_guidance, &mut view).await;
    assert_eq!(permission.guidance_prompt(), Some(p1));

    for ch in "yes check 1 and write a note".chars() {
        assert!(terminal
            .capture_with_guidance(
                press(KeyCode::Char(ch)),
                Some(p1),
                permission.guidance_prompt() == Some(p1),
            )
            .route(&rt, &mut view)
            .is_none());
    }
    view.draw().unwrap();
    let rendered = view.test_backend().to_string();
    assert!(
        rendered.contains("yes check 1 and write a note"),
        "all guidance characters must be captured verbatim without blocking:\n{rendered}"
    );
    assert!(!rendered.contains("Press Tab, then retry"));

    let submit_guidance = terminal
        .capture_with_guidance(
            press(KeyCode::Enter),
            Some(p1),
            permission.guidance_prompt() == Some(p1),
        )
        .route(&rt, &mut view)
        .expect("Enter in guidance must not be blocked by earlier card binding");
    rt.dispatch_input(submit_guidance, &mut view).await;
    assert_eq!(
        req1.await.unwrap(),
        ApprovalReply::DenyWithGuidance("yes check 1 and write a note".into())
    );
    assert_eq!(permission.guidance_prompt(), None);

    // Card 2: `'a'` and `'n'` typed inside p1 guidance must NOT poison p2 shortcuts.
    let req2 = tokio::spawn({
        let perm = permission.clone();
        let preview = make_preview("c2", "echo two");
        async move {
            perm.request_preview_reply(
                "bash",
                &preview,
                Some(PermissionGrant::Command {
                    command: "echo two".into(),
                }),
            )
            .await
        }
    });
    let ask2 = timeout(Duration::from_secs(2), asks.recv())
        .await
        .unwrap()
        .unwrap();
    let p2 = ask2.prompt_id;
    queue_permission_ask(&mut rt, &mut view, ask2);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    let allow_session = terminal
        .capture_with_guidance(
            press(KeyCode::Char('a')),
            Some(p2),
            permission.guidance_prompt() == Some(p2),
        )
        .route(&rt, &mut view)
        .expect("'a' on p2 must work immediately without Tab");
    rt.dispatch_input(allow_session, &mut view).await;
    assert_eq!(
        req2.await.unwrap(),
        ApprovalReply::Decision(PermissionDecision::AllowSession)
    );

    // Card 3: entering guidance via `'4'` and pressing `Esc` must cancel guidance even though
    // `Esc` was previously bound to Card 0c without Release.
    let req3 = tokio::spawn({
        let perm = permission.clone();
        let preview = make_preview("c3", "echo three");
        async move {
            perm.request_preview_reply(
                "bash",
                &preview,
                Some(PermissionGrant::Command {
                    command: "echo three".into(),
                }),
            )
            .await
        }
    });
    let ask3 = timeout(Duration::from_secs(2), asks.recv())
        .await
        .unwrap()
        .unwrap();
    let p3 = ask3.prompt_id;
    queue_permission_ask(&mut rt, &mut view, ask3);
    view.draw().unwrap();
    rt.publish_presented_permission(&view);
    let open3 = terminal
        .capture_with_guidance(
            press(KeyCode::Char('4')),
            Some(p3),
            permission.guidance_prompt() == Some(p3),
        )
        .route(&rt, &mut view)
        .expect("4 opens guidance on p3");
    rt.dispatch_input(open3, &mut view).await;
    assert_eq!(permission.guidance_prompt(), Some(p3));

    let cancel_guidance = terminal
        .capture_with_guidance(
            press(KeyCode::Esc),
            Some(p3),
            permission.guidance_prompt() == Some(p3),
        )
        .route(&rt, &mut view)
        .expect("Esc in guidance must cancel guidance instead of being blocked");
    rt.dispatch_input(cancel_guidance, &mut view).await;
    assert_eq!(permission.guidance_prompt(), None);
    assert!(rt.active_ask.is_some());

    let deny3 = terminal
        .capture_with_guidance(
            press(KeyCode::Char('n')),
            Some(p3),
            permission.guidance_prompt() == Some(p3),
        )
        .route(&rt, &mut view)
        .expect("'n' on p3 must work immediately without Tab");
    rt.dispatch_input(deny3, &mut view).await;
    assert_eq!(
        req3.await.unwrap(),
        ApprovalReply::Decision(PermissionDecision::Deny)
    );
}

#[tokio::test]
async fn settings_cycle_permission_toast_reflects_refreshed_effective_mode() {
    struct ToggleTrustSource {
        trust: Mutex<shell::WorkspaceTrust>,
    }

    #[async_trait::async_trait]
    impl shell::WorkspaceTrustSource for ToggleTrustSource {
        async fn resolve(&self, _ws: &protocol::WorkspaceIdentity) -> shell::WorkspaceTrust {
            *self.trust.lock().unwrap()
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let trust = Arc::new(ToggleTrustSource {
        trust: Mutex::new(shell::WorkspaceTrust::Trusted),
    });
    let (sampler, _probe) = scripted_handle(vec![]);
    let (permission, _asks_rx) = InteractivePermission::pair();
    let wiring = test_wiring()
        .with_storage(chat::SessionStorageLayout {
            root: cwd.join("sessions"),
        })
        .with_permission_mode(shell::PermissionMode::Default)
        .with_restore_persisted_permission_mode(false)
        .with_workspace_trust_source(trust.clone())
        .with_sampler_override(sampler);
    let handle = AgentHost::new_session(
        cwd.clone(),
        test_sampler_config(),
        permission.clone(),
        None,
        wiring,
    )
    .await
    .unwrap();
    let mut rt = runtime_with_handle(handle);
    rt.permission = permission.clone();
    let mut view = RecordingView::new();
    view.hosted = true;

    // Start in Trusted workspace so cached trust is Trusted.
    assert_eq!(
        rt.bind_and_sync_effective_permission(&mut view).await,
        (false, false, false)
    );

    // Trust changes to Untrusted before cycling permission through the Settings menu.
    *trust.trust.lock().unwrap() = shell::WorkspaceTrust::Untrusted;
    rt.dispatch_input(InputEvent::CycleSetting(SettingId::Permission), &mut view)
        .await;

    assert!(permission.accept_edits());
    let toasts = view.toasts.lock().unwrap().clone();
    assert_eq!(
        toasts.last().map(String::as_str),
        Some("accept-edits selected · default active (untrusted workspace)"),
        "settings permission cycle toast must reflect refreshed Untrusted effective mode: {toasts:?}"
    );
    let recorded_modes = view.permission_modes.lock().unwrap().clone();
    assert_eq!(recorded_modes.last().copied(), Some((false, false, false)));
    let mut tui = TuiView::headless_for_test(112, 32);
    rt.dispatch_input(InputEvent::Line("/settings".into()), &mut tui)
        .await;
    tui.draw().unwrap();
    assert!(tui
        .test_backend()
        .to_string()
        .contains("accept-edits · limited"));
    rt.dispatch_input(InputEvent::Line("/status".into()), &mut tui)
        .await;
    let lines = tui.overlays.detail_list.as_ref().unwrap().status_lines();
    for (key, value) in [
        ("permission", "default"),
        ("requested", "accept-edits"),
        ("workspace trust", "untrusted"),
    ] {
        assert!(lines.iter().any(|(k, v)| k.as_str() == key && v == value));
    }
}

mod resume_live_source_tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, SystemTime};

    fn set_mtime(path: &std::path::Path, time: SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    fn write_picker_session(
        path: &std::path::Path,
        namespace: &str,
        creation_source: Option<protocol::SessionCreationSource>,
        users: &[protocol::UserItem],
        metas: &[SessionMetaItem],
        append_corrupt: Option<&[u8]>,
    ) {
        let header = format!(r#"{{"schema_version":{}}}"#, chat::JSONL_SCHEMA_VERSION);
        let watermark = serde_json::json!({
            "type": "identity_watermark",
            "version": 1,
            "namespace": namespace,
            "history_epoch": 0,
            "next_sequence": 1,
        });
        let sys = ConversationItem::system("sys");
        let mut file = std::fs::File::create(path).unwrap();
        writeln!(file, "{header}").unwrap();
        writeln!(file, "{}", serde_json::to_string(&watermark).unwrap()).unwrap();
        writeln!(file, "{}", serde_json::to_string(&sys).unwrap()).unwrap();
        if let Some(source) = creation_source {
            let meta = ConversationItem::SessionMeta(SessionMetaItem {
                title: None,
                manual: false,
                creation_source: Some(source),
            });
            writeln!(file, "{}", serde_json::to_string(&meta).unwrap()).unwrap();
        }
        for user in users {
            writeln!(
                file,
                "{}",
                serde_json::to_string(&ConversationItem::User(user.clone())).unwrap()
            )
            .unwrap();
        }
        for meta in metas {
            writeln!(
                file,
                "{}",
                serde_json::to_string(&ConversationItem::SessionMeta(meta.clone())).unwrap()
            )
            .unwrap();
        }
        if let Some(bad) = append_corrupt {
            file.write_all(bad).unwrap();
            file.write_all(b"\n").unwrap();
        }
        file.sync_all().unwrap();
    }

    fn plain_user(text: &str) -> protocol::UserItem {
        let ConversationItem::User(user) = ConversationItem::user(text) else {
            unreachable!();
        };
        user
    }

    fn image_only_user() -> protocol::UserItem {
        let ConversationItem::User(mut user) = ConversationItem::user("") else {
            unreachable!();
        };
        user.images.push(ImageRef::path("screenshot.png"));
        user
    }

    #[test]
    fn resume_picker_entries_live_filters_long_image_sources_and_tiebreak() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir
            .path()
            .join("99999999-0000-7000-8000-000000000001.jsonl");
        write_picker_session(
            &current,
            "00000000000000000000000000000000",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("current session")],
            &[],
            None,
        );

        let long_path = dir
            .path()
            .join("17000000-0000-7000-8000-000000000010.jsonl");
        let long_prompt = "long-picker-prompt-".repeat(4 * 1024);
        assert!(long_prompt.len() > 64 * 1024);
        write_picker_session(
            &long_path,
            "11111111111111111111111111111111",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user(&long_prompt)],
            &[],
            None,
        );

        let img_path = dir
            .path()
            .join("17000000-0000-7000-8000-000000000020.jsonl");
        write_picker_session(
            &img_path,
            "22222222222222222222222222222222",
            None,
            &[image_only_user()],
            &[],
            None,
        );

        let empty_path = dir
            .path()
            .join("17000000-0000-7000-8000-000000000030.jsonl");
        write_picker_session(
            &empty_path,
            "33333333333333333333333333333333",
            Some(protocol::SessionCreationSource::Interactive),
            &[],
            &[],
            None,
        );

        let headless_path = dir
            .path()
            .join("17000000-0000-7000-8000-000000000040.jsonl");
        write_picker_session(
            &headless_path,
            "44444444444444444444444444444444",
            Some(protocol::SessionCreationSource::Headless),
            &[plain_user("headless session")],
            &[],
            None,
        );

        let unreadable_path = dir
            .path()
            .join("17000000-0000-7000-8000-000000000050.jsonl");
        write_picker_session(
            &unreadable_path,
            "55555555555555555555555555555555",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("bad v4")],
            &[],
            Some(
                br#"{"type":"tool_result","tool_call_id":"c1","content":"ok","acp_identity":123}"#,
            ),
        );

        let tie_a = dir
            .path()
            .join("17000000-0000-7000-8000-00000000006a.jsonl");
        let tie_b = dir
            .path()
            .join("17000000-0000-7000-8000-00000000006b.jsonl");
        write_picker_session(
            &tie_a,
            "66666666666666666666666666666666",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("tie a")],
            &[],
            None,
        );
        write_picker_session(
            &tie_b,
            "77777777777777777777777777777777",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("tie b")],
            &[],
            None,
        );

        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        set_mtime(&long_path, base);
        set_mtime(&img_path, base + Duration::from_secs(10));
        set_mtime(&empty_path, base + Duration::from_secs(20));
        set_mtime(&headless_path, base + Duration::from_secs(30));
        set_mtime(&unreadable_path, base + Duration::from_secs(40));
        set_mtime(&tie_a, base + Duration::from_secs(50));
        set_mtime(&tie_b, base + Duration::from_secs(50));
        set_mtime(&current, base + Duration::from_secs(60));

        let entries = resume_picker_entries(&current).unwrap();
        let ordered: Vec<_> = entries
            .iter()
            .map(|e| (&e.path, e.title.as_str(), e.creation_source))
            .collect();
        assert_eq!(ordered.len(), 5, "entries={entries:?}");
        assert_eq!(ordered[0].0, &tie_b);
        assert_eq!(ordered[0].1, "tie b");
        assert_eq!(
            ordered[0].2,
            Some(protocol::SessionCreationSource::Interactive)
        );

        assert_eq!(ordered[1].0, &tie_a);
        assert_eq!(ordered[1].1, "tie a");

        assert_eq!(ordered[2].0, &headless_path);
        assert_eq!(ordered[2].1, "headless session");
        assert_eq!(
            ordered[2].2,
            Some(protocol::SessionCreationSource::Headless)
        );

        assert_eq!(ordered[3].0, &img_path);
        assert_eq!(ordered[3].1, "Untitled session");
        assert_eq!(ordered[3].2, None);

        assert_eq!(ordered[4].0, &long_path);
        assert!(ordered[4].1.starts_with("long-picker-prompt-"));
        assert_eq!(
            ordered[4].2,
            Some(protocol::SessionCreationSource::Interactive)
        );
    }

    #[tokio::test]
    async fn picker_reports_partial_history() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir
            .path()
            .join("17000000-0000-7000-8000-000000000099.jsonl");
        write_picker_session(
            &current,
            "88888888888888888888888888888888",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("current")],
            &[],
            None,
        );
        let older_valid = dir
            .path()
            .join("17000000-0000-7000-8000-000000000001.jsonl");
        write_picker_session(
            &older_valid,
            "99999999999999999999999999999999",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("valid older session")],
            &[],
            None,
        );
        let newest_corrupt = dir
            .path()
            .join("17000000-0000-7000-8000-000000000002.jsonl");
        write_picker_session(
            &newest_corrupt,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("corrupt newer")],
            &[],
            Some(br#"{"type":"user","content":"torn"#),
        );

        let mut rt = runtime_at(&current);
        rt.handle = spawn_idle_handle_at(current.clone());
        let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
        assert!(open_session_picker(&mut rt, &mut view));
        pump_resume_events(&mut rt, &mut view, true).await;
        let pickers = view.session_pickers.lock().unwrap();
        let entries = pickers.last().unwrap().as_ref().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, older_valid);

        let systems = view.systems.lock().unwrap();
        assert!(
            systems
                .iter()
                .any(|line| line.contains("1") && line.contains("unreadable")),
            "expected partial history warning in systems: {systems:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reopening_resume_picker_reads_current_session_logs() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(cwd_dir.path()).unwrap();
        let storage_dir = tempfile::tempdir().unwrap();
        let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();

        // Keep the first reply above the short-history cutoff even after the prompt rewrite.
        let (init_sampler, _) =
            scripted_handle(vec![completed_text(&sampler::scripted::summary_body(640))]);
        let init_wiring = crate::interactive_session_wiring(
            test_wiring()
                .with_storage(chat::SessionStorageLayout {
                    root: storage_root.clone(),
                })
                .with_sampler_override(init_sampler),
        );
        let init_handle = AgentHost::new_session_with_max_turns(
            cwd.clone(),
            test_sampler_config(),
            Arc::new(AtomicPermission::allow_all()),
            None,
            None,
            init_wiring,
        )
        .await
        .unwrap();
        let initial_prompt = "Initial prompt abcdefg";
        let rewritten_prompt = "Second actual prompt!!";
        assert_eq!(initial_prompt.len(), rewritten_prompt.len());
        assert!(matches!(
            prompt_and_wait_fork_helper(&init_handle, "p-init", initial_prompt).await,
            TurnOutcome::Completed { .. }
        ));
        let target = init_handle.session_path();
        init_handle.shutdown().await.unwrap();
        init_handle.shutdown_history().await.unwrap();
        drop(init_handle);

        let sessions_dir = target.parent().unwrap().to_path_buf();
        let current = sessions_dir.join("17000000-0000-7000-8000-000000000099.jsonl");
        write_picker_session(
            &current,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("current")],
            &[],
            None,
        );
        let dir_manifest_path = sessions_dir.join(".manifest.json");
        let dir_manifest_bytes = br#"{"version":1,"sessions":[]}"#;
        std::fs::write(&dir_manifest_path, dir_manifest_bytes).unwrap();
        let session_manifest_path = chat::session_manifest_path(&target);
        let session_manifest_bytes = std::fs::read(&session_manifest_path).unwrap();

        let mut rt = runtime_at(&current);
        rt.handle = spawn_idle_handle_at(current.clone());
        let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
        view.hosted = true;
        assert!(open_session_picker(&mut rt, &mut view));
        pump_resume_events(&mut rt, &mut view, true).await;
        {
            let pickers = view.session_pickers.lock().unwrap();
            let first = pickers.last().unwrap().as_ref().unwrap();
            assert_eq!(first.len(), 1);
            assert_eq!(first[0].path, target);
            assert_eq!(first[0].title, initial_prompt);
            assert_eq!(
                first[0].creation_source,
                Some(protocol::SessionCreationSource::Interactive)
            );
        }

        // (a) Equal-byte-length rewrite on the same filename without Manual title:
        // reopening the picker reflects the rewritten user prompt and leaves manifests unchanged.
        let initial_raw = std::fs::read_to_string(&target).unwrap();
        let rewritten_raw = initial_raw.replacen(initial_prompt, rewritten_prompt, 1);
        assert_eq!(rewritten_raw.len(), initial_raw.len());
        std::fs::write(&target, rewritten_raw.as_bytes()).unwrap();

        assert!(open_session_picker(&mut rt, &mut view));
        pump_resume_events(&mut rt, &mut view, true).await;
        {
            let pickers = view.session_pickers.lock().unwrap();
            let after_rewrite = pickers.last().unwrap().as_ref().unwrap();
            assert_eq!(after_rewrite.len(), 1);
            assert_eq!(after_rewrite[0].path, target);
            assert_eq!(after_rewrite[0].title, rewritten_prompt);
            assert_eq!(
                after_rewrite[0].creation_source,
                Some(protocol::SessionCreationSource::Interactive)
            );
        }
        assert_eq!(
            std::fs::read(&dir_manifest_path).unwrap(),
            dir_manifest_bytes
        );
        assert_eq!(
            std::fs::read(&session_manifest_path).unwrap(),
            session_manifest_bytes
        );

        // (b) Rename, compact, and rewind on the same session, reopening picker after each step.
        let compact_summary = format!(
            "<summary>\nreopen compact summary {}\n</summary>",
            sampler::scripted::summary_body(520)
        );
        let (reopen_sampler, _) = scripted_handle(vec![
            completed_text("reply two"),
            completed_text(&compact_summary),
        ]);
        let mut reopen_wiring = crate::interactive_session_wiring(
            test_wiring()
                .with_storage(chat::SessionStorageLayout { root: storage_root })
                .with_sampler_override(reopen_sampler),
        );
        let sampler = test_sampler_config();
        let route_memory = crate::session_ui::RouteMemory::install(&mut reopen_wiring, &sampler);
        let (permission, asks_rx) = InteractivePermission::pair();
        let live = Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
        let factory = crate::session_ui::host_session_factory(
            cwd.clone(),
            route_memory,
            permission.clone(),
            None,
            reopen_wiring.clone(),
            live,
            Vec::new(),
        );
        let handle = AgentHost::new_session_with_max_turns(
            cwd,
            sampler.clone(),
            Arc::new(AtomicPermission::allow_all()),
            Some(target.clone()),
            None,
            reopen_wiring.clone(),
        )
        .await
        .unwrap();
        let events = handle.subscribe().unwrap();
        let (input_tx, input_rx) = input_event_channel();
        let mut loop_view = RecordingView::new();
        let turn_ended = loop_view.turn_ended.clone();
        let systems = loop_view.systems.clone();
        let ui = tokio::spawn(async move {
            run_session_loop_with_factory(
                handle,
                events,
                permission,
                asks_rx,
                input_rx,
                None,
                None,
                sampler,
                reopen_wiring,
                factory,
                &mut loop_view,
            )
            .await
        });

        input_tx
            .send(InputEvent::Line("Second turn before compact".into()))
            .unwrap();
        wait_fork_cond(|| turn_ended.load(Ordering::SeqCst) >= 1, "turn 2 finishes").await;
        input_tx
            .send(InputEvent::Line("/rename Manual title".into()))
            .unwrap();
        wait_fork_cond(
            || systems.lock().unwrap().iter().any(|s| s == "renamed"),
            "rename finishes",
        )
        .await;
        input_tx.send(InputEvent::Line("/compact".into())).unwrap();
        wait_fork_cond(
            || {
                std::fs::read_to_string(&target)
                    .map(|text| text.contains("reopen compact summary"))
                    .unwrap_or(false)
            },
            "compact finishes",
        )
        .await;
        sleep(Duration::from_millis(100)).await;

        assert!(open_session_picker(&mut rt, &mut view));
        pump_resume_events(&mut rt, &mut view, true).await;
        {
            let pickers = view.session_pickers.lock().unwrap();
            let after_compact = pickers.last().unwrap().as_ref().unwrap();
            assert_eq!(after_compact.len(), 1);
            assert_eq!(after_compact[0].path, target);
            assert_eq!(after_compact[0].title, "Manual title");
            assert_eq!(
                after_compact[0].creation_source,
                Some(protocol::SessionCreationSource::Interactive)
            );
        }
        assert_eq!(
            std::fs::read(&dir_manifest_path).unwrap(),
            dir_manifest_bytes
        );
        assert_eq!(
            std::fs::read(&session_manifest_path).unwrap(),
            session_manifest_bytes
        );

        input_tx
            .send(InputEvent::RewindConfirm { target: 2 })
            .unwrap();
        wait_fork_cond(
            || systems.lock().unwrap().iter().any(|s| s == "rewound"),
            "rewind finishes",
        )
        .await;

        assert!(open_session_picker(&mut rt, &mut view));
        pump_resume_events(&mut rt, &mut view, true).await;
        {
            let pickers = view.session_pickers.lock().unwrap();
            let after_rewind = pickers.last().unwrap().as_ref().unwrap();
            assert_eq!(after_rewind.len(), 1);
            assert_eq!(after_rewind[0].path, target);
            assert_eq!(after_rewind[0].title, "Manual title");
            assert_eq!(
                after_rewind[0].creation_source,
                Some(protocol::SessionCreationSource::Interactive)
            );
        }
        assert_eq!(
            std::fs::read(&dir_manifest_path).unwrap(),
            dir_manifest_bytes
        );
        assert_eq!(
            std::fs::read(&session_manifest_path).unwrap(),
            session_manifest_bytes
        );

        input_tx.send(InputEvent::Line("/exit".into())).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(10), ui).await.unwrap().unwrap(),
            0
        );

        // (c) Delete the session and reopen the picker: entry is removed live.
        assert!(chat::delete_history_at_path(target.clone()).await.unwrap());
        assert!(open_session_picker(&mut rt, &mut view));
        pump_resume_events(&mut rt, &mut view, true).await;
        {
            let pickers = view.session_pickers.lock().unwrap();
            let after_delete = pickers.last().unwrap().as_ref().unwrap();
            assert!(
                after_delete.is_empty(),
                "deleted session must disappear: {after_delete:?}"
            );
        }
        assert_eq!(
            std::fs::read(&dir_manifest_path).unwrap(),
            dir_manifest_bytes
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interactive_fork_sets_its_own_creation_source() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(cwd_dir.path()).unwrap();
        let storage_dir = tempfile::tempdir().unwrap();
        let storage_root = std::fs::canonicalize(storage_dir.path()).unwrap();

        // Case A: Headless session with compacted rewind archive + manual title, resumed in TUI and forked.
        let headless_summary = format!(
            "<summary>\ncompact summary {}\n</summary>",
            sampler::scripted::summary_body(520)
        );
        let (headless_sampler, _) = scripted_handle(vec![
            // The fork must inherit an actual compacted archive.
            completed_text(&sampler::scripted::summary_body(640)),
            completed_text("answer two"),
            completed_text(&headless_summary),
        ]);
        let headless_wiring = test_wiring()
            .with_storage(chat::SessionStorageLayout {
                root: storage_root.clone(),
            })
            .with_interaction_mode(agent::InteractionMode::Headless)
            .with_session_creation_source(protocol::SessionCreationSource::Headless)
            .with_sampler_override(headless_sampler);
        let headless = AgentHost::new_session_with_max_turns(
            cwd.clone(),
            test_sampler_config(),
            Arc::new(AtomicPermission::allow_all()),
            None,
            None,
            headless_wiring,
        )
        .await
        .unwrap();
        let source_path = headless.session_path();
        assert!(matches!(
            prompt_and_wait_fork_helper(&headless, "p1", "turn 1").await,
            TurnOutcome::Completed { .. }
        ));
        assert!(matches!(
            prompt_and_wait_fork_helper(&headless, "p2", "turn 2").await,
            TurnOutcome::Completed { .. }
        ));
        headless
            .push_item(ConversationItem::SessionMeta(SessionMetaItem {
                title: Some("Headless Manual Title".into()),
                manual: true,
                creation_source: None,
            }))
            .await
            .unwrap();
        let (compact_tx, compact_rx) = oneshot::channel();
        headless.send(SessionCommand::Compact {
            focus: None,
            respond_to: compact_tx,
        });
        assert!(timeout(Duration::from_secs(5), compact_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap());
        headless.shutdown().await.unwrap();
        headless.shutdown_history().await.unwrap();
        drop(headless);

        let fork_summary = format!(
            "<summary>\nfork compact summary {}\n</summary>",
            sampler::scripted::summary_body(520)
        );
        let (resume_sampler, _) = scripted_handle(vec![]);
        let resume_wiring = test_wiring()
            .with_storage(chat::SessionStorageLayout {
                root: storage_root.clone(),
            })
            .with_session_creation_source(protocol::SessionCreationSource::Interactive)
            .with_sampler_override(resume_sampler);
        let compact_started = Arc::new(Notify::new());
        let compact_release = Arc::new(Notify::new());
        let (tui_sampler, _) = scripted_handle(vec![
            completed_text("fork answer three"),
            gated_text(&compact_started, &compact_release, &fork_summary),
        ]);
        let mut factory_wiring = test_wiring()
            .with_storage(chat::SessionStorageLayout {
                root: storage_root.clone(),
            })
            .with_session_creation_source(protocol::SessionCreationSource::Interactive)
            .with_sampler_override(tui_sampler);
        let sampler = test_sampler_config();
        let route_memory = crate::session_ui::RouteMemory::install(&mut factory_wiring, &sampler);
        let (permission, asks_rx) = InteractivePermission::pair();
        let live = Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
        let factory = crate::session_ui::host_session_factory(
            cwd.clone(),
            route_memory,
            permission.clone(),
            None,
            factory_wiring,
            live,
            Vec::new(),
        );
        let resumed_handle = AgentHost::new_session_with_max_turns(
            cwd.clone(),
            sampler.clone(),
            Arc::new(AtomicPermission::allow_all()),
            Some(source_path.clone()),
            None,
            resume_wiring.clone(),
        )
        .await
        .unwrap();
        let events = resumed_handle.subscribe().unwrap();
        let (input_tx, input_rx) = input_event_channel();
        let mut view = RecordingView::new();
        let bound_changes = view.bound_changes.clone();
        let turn_ended = view.turn_ended.clone();
        let queue = view.queue.clone();
        let idle = view.cancelling_cleared.clone();
        let systems = view.systems.clone();
        let ui = tokio::spawn(async move {
            run_session_loop_with_factory(
                resumed_handle,
                events,
                permission,
                asks_rx,
                input_rx,
                None,
                None,
                sampler,
                resume_wiring,
                factory,
                &mut view,
            )
            .await
        });

        let before_fork_source_bytes = std::fs::read(&source_path).unwrap();
        input_tx.send(InputEvent::Line("/fork".into())).unwrap();
        // The changes view rebinds before the fork title is persisted.
        wait_fork_cond(
            || {
                bound_changes.lock().unwrap().len() >= 2
                    && systems
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|msg| msg.starts_with("Forked from"))
            },
            "interactive fork completes",
        )
        .await;
        let fork_id = bound_changes.lock().unwrap().last().unwrap().clone();
        let fork_path = source_path
            .parent()
            .unwrap()
            .join(format!("{fork_id}.jsonl"));
        assert_ne!(fork_path, source_path);

        // Forking leaves source log completely untouched and preserves its Headless source.
        assert_eq!(
            std::fs::read(&source_path).unwrap(),
            before_fork_source_bytes
        );
        let source_meta_sources: Vec<_> = std::fs::read_to_string(&source_path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<ConversationItem>(line).ok())
            .filter_map(|item| match item {
                ConversationItem::SessionMeta(meta) => meta.creation_source,
                _ => None,
            })
            .collect();
        assert_eq!(
            source_meta_sources,
            vec![protocol::SessionCreationSource::Headless]
        );
        match chat::inspect_resume_log(&fork_path) {
            chat::ResumeEligibility::Resumable(meta) => {
                assert_eq!(
                    meta.creation_source,
                    Some(protocol::SessionCreationSource::Interactive),
                    "forked session must stamp Interactive immediately"
                );
                assert_eq!(meta.title, "Headless Manual Title (fork)");
            }
            other => panic!("expected forked log to be Resumable, got {other:?}"),
        }

        let sessions_dir = source_path.parent().unwrap();
        assert_eq!(
            chat::latest_interactive_session_path(sessions_dir)
                .unwrap()
                .as_ref(),
            Some(&fork_path)
        );
        let picker_entries = resume_picker_entries(&source_path).unwrap();
        assert!(picker_entries.iter().any(|e| {
            e.path == fork_path
                && e.creation_source == Some(protocol::SessionCreationSource::Interactive)
                && e.title == "Headless Manual Title (fork)"
        }));

        // Exercise rename, compact, and rewind on the forked session.
        input_tx
            .send(InputEvent::Line("/rename Fork Renamed".into()))
            .unwrap();
        wait_fork_cond(
            || systems.lock().unwrap().iter().any(|s| s == "renamed"),
            "fork rename finishes",
        )
        .await;
        input_tx
            .send(InputEvent::Line("turn three".into()))
            .unwrap();
        wait_fork_cond(
            || turn_ended.load(Ordering::SeqCst) >= 1 && !queue.lock().unwrap().busy(),
            "fork turn finishes",
        )
        .await;
        input_tx.send(InputEvent::Line("/compact".into())).unwrap();
        timeout(Duration::from_secs(15), compact_started.notified())
            .await
            .expect("fork compact starts");
        // The file can be published before the UI receives the compact reply.
        // Count idle transitions only after this compact is in flight.
        let before_idle = idle.load(Ordering::SeqCst);
        compact_release.notify_one();
        wait_fork_cond(
            || {
                idle.load(Ordering::SeqCst) > before_idle
                    && std::fs::read_to_string(&fork_path)
                        .map(|text| text.contains("fork compact summary"))
                        .unwrap_or(false)
            },
            "fork compact finishes",
        )
        .await;
        input_tx
            .send(InputEvent::RewindConfirm { target: 2 })
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            if systems.lock().unwrap().iter().any(|s| s == "rewound") {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "timed out waiting for fork rewind; systems={:?}",
                    systems.lock().unwrap()
                );
            }
            sleep(Duration::from_millis(10)).await;
        }

        match chat::inspect_resume_log(&fork_path) {
            chat::ResumeEligibility::Resumable(meta) => {
                assert_eq!(
                    meta.creation_source,
                    Some(protocol::SessionCreationSource::Interactive),
                    "forked session must retain Interactive after rename, compact, and rewind"
                );
                assert_eq!(meta.title, "Fork Renamed");
            }
            other => panic!("expected Resumable after rename/compact/rewind, got {other:?}"),
        }
        input_tx.send(InputEvent::Line("/exit".into())).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(10), ui).await.unwrap().unwrap(),
            0
        );
        let reopened_fork = ChatStateHandle::load(fork_path.clone(), "sys".into())
            .await
            .expect("forked v4 history must reload and validate cleanly");
        reopened_fork.shutdown_history().await.unwrap();

        // Case B: Forking from a legacy session missing creation_source stamps Interactive on the fork.
        let (_, legacy_path) = chat::create_session_file(sessions_dir).unwrap();
        write_picker_session(
            &legacy_path,
            "dddddddddddddddddddddddddddddddd",
            None,
            &[plain_user("legacy source prompt")],
            &[],
            None,
        );
        let (legacy_sampler, _) = scripted_handle(vec![]);
        let mut legacy_wiring = test_wiring()
            .with_storage(chat::SessionStorageLayout { root: storage_root })
            .with_session_creation_source(protocol::SessionCreationSource::Interactive)
            .with_sampler_override(legacy_sampler);
        let sampler2 = test_sampler_config();
        let route_memory2 = crate::session_ui::RouteMemory::install(&mut legacy_wiring, &sampler2);
        let (perm2, asks2) = InteractivePermission::pair();
        let live2 = Arc::new(AtomicU8::new(sampler2.auto_compact_threshold_percent));
        let factory2 = crate::session_ui::host_session_factory(
            cwd.clone(),
            route_memory2,
            perm2.clone(),
            None,
            legacy_wiring.clone(),
            live2,
            Vec::new(),
        );
        let legacy_handle = AgentHost::new_session_with_max_turns(
            cwd,
            sampler2.clone(),
            Arc::new(AtomicPermission::allow_all()),
            Some(legacy_path.clone()),
            None,
            legacy_wiring.clone(),
        )
        .await
        .unwrap();
        let before_fork_legacy_bytes = std::fs::read(&legacy_path).unwrap();
        let events2 = legacy_handle.subscribe().unwrap();
        let (tx2, rx2) = input_event_channel();
        let mut view2 = RecordingView::new();
        let bound2 = view2.bound_changes.clone();
        let systems2 = view2.systems.clone();
        let ui2 = tokio::spawn(async move {
            run_session_loop_with_factory(
                legacy_handle,
                events2,
                perm2,
                asks2,
                rx2,
                None,
                None,
                sampler2,
                legacy_wiring,
                factory2,
                &mut view2,
            )
            .await
        });

        tx2.send(InputEvent::Line("/fork".into())).unwrap();
        wait_fork_cond(
            || {
                bound2.lock().unwrap().len() >= 2
                    && systems2
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|msg| msg.starts_with("Forked from"))
            },
            "legacy fork completes",
        )
        .await;
        let legacy_fork_id = bound2.lock().unwrap().last().unwrap().clone();
        let legacy_fork = sessions_dir.join(format!("{legacy_fork_id}.jsonl"));
        assert_eq!(
            std::fs::read(&legacy_path).unwrap(),
            before_fork_legacy_bytes
        );
        match chat::inspect_resume_log(&legacy_path) {
            chat::ResumeEligibility::Resumable(meta) => assert_eq!(meta.creation_source, None),
            other => panic!("expected legacy source untouched, got {other:?}"),
        }
        match chat::inspect_resume_log(&legacy_fork) {
            chat::ResumeEligibility::Resumable(meta) => {
                assert_eq!(
                    meta.creation_source,
                    Some(protocol::SessionCreationSource::Interactive)
                );
                assert_eq!(meta.title, "legacy source prompt (fork)");
            }
            other => panic!("expected legacy fork Resumable, got {other:?}"),
        }
        tx2.send(InputEvent::Line("/exit".into())).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(10), ui2)
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }

    async fn prompt_and_wait_fork_helper(
        handle: &SessionHandle,
        prompt_id: &str,
        text: &str,
    ) -> TurnOutcome {
        let (tx, rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: prompt_id.into(),
            text: text.into(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
            image_spans: Vec::new(),
        });
        timeout(Duration::from_secs(8), rx).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn resume_batches_keep_selection_by_id_and_preview_is_explicit() {
        use crate::session_ui::ResumeScanTestHooks;
        use crate::ui::{ResumePreviewRequest, ResumeScanStatus};

        struct BatchedHook {
            batch1_paths: Vec<PathBuf>,
            batch2_path: PathBuf,
            batch1_sent_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            allow_batch2_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            preview_reads: AtomicUsize,
        }

        impl ResumeScanTestHooks for BatchedHook {
            fn batch_size(&self) -> Option<usize> {
                Some(2)
            }

            fn on_list_dir(&self, _dir: &std::path::Path) -> Option<std::io::Result<Vec<PathBuf>>> {
                let mut out = self.batch1_paths.clone();
                out.push(self.batch2_path.clone());
                Some(Ok(out))
            }

            fn on_before_inspect_candidate(
                &self,
                _generation: u64,
                path: &std::path::Path,
                _should_cancel: &dyn Fn() -> bool,
            ) {
                if path == self.batch2_path {
                    if let Some(tx) = self.batch1_sent_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.allow_batch2_rx.lock().unwrap().take() {
                        let _ = rx.recv();
                    }
                }
            }

            fn on_before_preview(&self, _request: &ResumePreviewRequest, _path: &std::path::Path) {
                self.preview_reads.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let current = dir
            .path()
            .join("17000000-0000-7000-8000-000000000099.jsonl");
        write_picker_session(
            &current,
            "00000000000000000000000000000000",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("current")],
            &[],
            None,
        );
        let older_a = dir
            .path()
            .join("17000000-0000-7000-8000-000000000010.jsonl");
        let older_b = dir
            .path()
            .join("17000000-0000-7000-8000-000000000005.jsonl");
        let newest_c = dir
            .path()
            .join("17000000-0000-7000-8000-000000000050.jsonl");
        write_picker_session(
            &older_a,
            "11111111111111111111111111111111",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("older alpha")],
            &[],
            None,
        );
        write_picker_session(
            &older_b,
            "22222222222222222222222222222222",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("older beta preview sentinel")],
            &[],
            None,
        );
        write_picker_session(
            &newest_c,
            "33333333333333333333333333333333",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("newest gamma")],
            &[],
            None,
        );
        let base = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        set_mtime(&older_b, base);
        set_mtime(&older_a, base + Duration::from_secs(10));
        set_mtime(&newest_c, base + Duration::from_secs(20));
        set_mtime(&current, base + Duration::from_secs(30));

        let (batch1_sent_tx, batch1_sent_rx) = std::sync::mpsc::channel();
        let (allow_batch2_tx, allow_batch2_rx) = std::sync::mpsc::channel();
        let hook = Arc::new(BatchedHook {
            batch1_paths: vec![older_a.clone(), older_b.clone()],
            batch2_path: newest_c.clone(),
            batch1_sent_tx: Mutex::new(Some(batch1_sent_tx)),
            allow_batch2_rx: Mutex::new(Some(allow_batch2_rx)),
            preview_reads: AtomicUsize::new(0),
        });

        let mut rt = runtime_at(&current);
        rt.handle = spawn_idle_handle_at(current.clone());
        rt.set_resume_scan_test_hooks(Some(hook.clone()));
        let mut view = TuiView::headless_for_test(90, 24);
        assert!(open_session_picker(&mut rt, &mut view));

        // Wait until worker finished batch 1 and paused before candidate 3.
        tokio::task::spawn_blocking(move || batch1_sent_rx.recv().unwrap())
            .await
            .unwrap();
        let ev1 = timeout(Duration::from_secs(5), rt.resume_scan_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev1.update.status, ResumeScanStatus::Batch(ref rows) if rows.len() == 2));
        rt.handle_resume_scan_event(ev1, &mut view);

        // Move selection down to older_b; no preview read may occur.
        assert!(view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)
            ))
            .is_none());
        view.draw().unwrap();
        let previously_selected_id = view
            .overlays
            .resume
            .as_ref()
            .unwrap()
            .selected_session_id()
            .unwrap()
            .to_string();
        assert_eq!(
            previously_selected_id,
            "17000000-0000-7000-8000-000000000005"
        );
        let preview_reads_after_arrow_down = hook.preview_reads.load(Ordering::SeqCst);
        assert_eq!(preview_reads_after_arrow_down, 0);

        // Release batch 2 (which inserts newest_c at the front of the sorted list).
        allow_batch2_tx.send(()).unwrap();
        pump_resume_events(&mut rt, &mut view, true).await;
        view.draw().unwrap();
        let selected_after_batch = view
            .overlays
            .resume
            .as_ref()
            .unwrap()
            .selected_session_id()
            .unwrap()
            .to_string();
        assert_eq!(selected_after_batch, previously_selected_id);
        assert_eq!(hook.preview_reads.load(Ordering::SeqCst), 0);

        // Explicit Right arrow requests transcript preview off the event loop.
        let req_ev = view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            ))
            .expect("Right arrow emits LoadResumePreview");
        rt.dispatch_input(req_ev, &mut view).await;
        let preview_ev = timeout(Duration::from_secs(5), rt.resume_preview_rx.recv())
            .await
            .unwrap()
            .unwrap();
        rt.handle_resume_preview_event(preview_ev, &mut view);
        let preview_reads_after_right = hook.preview_reads.load(Ordering::SeqCst);
        assert_eq!(preview_reads_after_right, 1);
        view.draw().unwrap();
        let rendered = view.test_backend().to_string();
        assert!(
            rendered.contains("older beta preview sentinel"),
            "{rendered}"
        );
    }

    #[tokio::test]
    async fn resume_tabs_reset_search_and_ignore_stale_previews() {
        use crate::session_ui::ResumeScanTestHooks;
        use crate::ui::{ResumePage, ResumePreviewRequest, ResumeScanStatus, ResumeScanUpdate};

        struct PreviewGateHook {
            blocked_req_id: Mutex<Option<u64>>,
            entered_tx: Mutex<Option<std::sync::mpsc::Sender<u64>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }

        impl ResumeScanTestHooks for PreviewGateHook {
            fn on_before_preview(&self, request: &ResumePreviewRequest, _path: &std::path::Path) {
                let target = *self.blocked_req_id.lock().unwrap();
                if target == Some(request.request_id) {
                    if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                        let _ = tx.send(request.request_id);
                    }
                    if let Some(rx) = self.release_rx.lock().unwrap().take() {
                        let _ = rx.recv();
                    }
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let current = dir
            .path()
            .join("17000000-0000-7000-8000-000000000099.jsonl");
        write_picker_session(
            &current,
            "00000000000000000000000000000000",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("current")],
            &[],
            None,
        );
        let inter = dir
            .path()
            .join("17000000-0000-7000-8000-000000000010.jsonl");
        let head = dir
            .path()
            .join("17000000-0000-7000-8000-000000000020.jsonl");
        write_picker_session(
            &inter,
            "11111111111111111111111111111111",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("interactive line sentinel")],
            &[],
            None,
        );
        write_picker_session(
            &head,
            "22222222222222222222222222222222",
            Some(protocol::SessionCreationSource::Headless),
            &[plain_user("headless line sentinel")],
            &[],
            None,
        );

        let (entered1_tx, entered1_rx) = std::sync::mpsc::channel();
        let (release1_tx, release1_rx) = std::sync::mpsc::channel();
        let hook = Arc::new(PreviewGateHook {
            blocked_req_id: Mutex::new(Some(1)),
            entered_tx: Mutex::new(Some(entered1_tx)),
            release_rx: Mutex::new(Some(release1_rx)),
        });

        let mut rt = runtime_at(&current);
        rt.handle = spawn_idle_handle_at(current.clone());
        rt.set_resume_scan_test_hooks(Some(hook.clone()));
        let mut view = TuiView::headless_for_test(90, 24);
        assert!(open_session_picker(&mut rt, &mut view));
        pump_resume_events(&mut rt, &mut view, true).await;

        // Filter on Sessions, exit search mode keeping query, and expand interactive row.
        assert!(view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)
            ))
            .is_none());
        for ch in "interactive".chars() {
            assert!(view
                .handle_crossterm(crossterm::event::Event::Key(
                    crossterm::event::KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
                ))
                .is_none());
        }
        assert!(view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)
            ))
            .is_none());
        let req1_ev = view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            ))
            .expect("Right emits preview request 1");
        rt.dispatch_input(req1_ev, &mut view).await;
        tokio::task::spawn_blocking(move || entered1_rx.recv().unwrap())
            .await
            .unwrap();

        // Switch page to Headless: clears search and collapses expanded row.
        assert!(view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)
            ))
            .is_none());
        let current_page = view.overlays.resume.as_ref().unwrap().page;
        let query_after_switch = view.overlays.modal_list.query.clone();
        assert_eq!(current_page, ResumePage::Headless);
        assert_eq!(query_after_switch, "");

        // Release old preview from Sessions page; verify switched page rejects it.
        release1_tx.send(()).unwrap();
        let stale_outcome = timeout(Duration::from_secs(5), rt.resume_preview_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let switched_page_accepts_old_preview = view
            .overlays
            .resume
            .as_mut()
            .unwrap()
            .apply_preview(stale_outcome.request.clone(), stale_outcome.result.clone());

        // Re-expand the same headless row while previous request for it is in flight.
        let (entered2_tx, entered2_rx) = std::sync::mpsc::channel();
        let (release2_tx, release2_rx) = std::sync::mpsc::channel();
        *hook.blocked_req_id.lock().unwrap() = Some(2);
        *hook.entered_tx.lock().unwrap() = Some(entered2_tx);
        *hook.release_rx.lock().unwrap() = Some(release2_rx);

        let head_req1 = view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            ))
            .expect("Right emits headless request 2");
        rt.dispatch_input(head_req1, &mut view).await;
        tokio::task::spawn_blocking(move || entered2_rx.recv().unwrap())
            .await
            .unwrap();

        // Collapse and re-expand the same row -> request_id 3.
        assert!(view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)
            ))
            .is_none());
        let head_req2 = view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            ))
            .expect("Re-expand emits headless request 3");
        rt.dispatch_input(head_req2, &mut view).await;
        let fresh_outcome = timeout(Duration::from_secs(5), rt.resume_preview_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fresh_outcome.request.request_id, 3);
        rt.handle_resume_preview_event(fresh_outcome, &mut view);

        // Now release old request_id 2; re-expanded row must ignore it.
        release2_tx.send(()).unwrap();
        let old_head_outcome = timeout(Duration::from_secs(5), rt.resume_preview_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old_head_outcome.request.request_id, 2);
        let reexpanded_row_accepts_old_request = view
            .overlays
            .resume
            .as_mut()
            .unwrap()
            .apply_preview(old_head_outcome.request, old_head_outcome.result);

        assert!(!switched_page_accepts_old_preview && !reexpanded_row_accepts_old_request);

        // Switch workspace -> old generation scan update must be ignored.
        let ws2_dir = tempfile::tempdir().unwrap();
        let ws2_current = ws2_dir
            .path()
            .join("17000000-0000-7000-8000-000000000088.jsonl");
        rt.handle = spawn_idle_handle_at(ws2_current.clone());
        assert!(open_session_picker(&mut rt, &mut view));
        let old_gen_scan = ResumeScanUpdate {
            generation: 1,
            status: ResumeScanStatus::Batch(vec![SessionPickerEntry {
                last_turn: None,
                path: inter,
                title: "stale workspace entry".into(),
                detail: "just now".into(),
                modified: std::time::SystemTime::UNIX_EPOCH,
                id: Some("17000000-0000-7000-8000-000000000010".into()),
                created_at: None,
                git_branch: None,
                creation_source: None,
            }]),
        };
        let switched_workspace_accepts_old_scan = view
            .overlays
            .resume
            .as_mut()
            .unwrap()
            .apply_scan(old_gen_scan);
        assert!(!switched_workspace_accepts_old_scan);
    }

    #[tokio::test]
    async fn resume_reopen_cancels_old_scan_and_keeps_latest_request() {
        use crate::session_ui::ResumeScanTestHooks;

        struct CancelRaceHook {
            ws1_dir: PathBuf,
            ws1_cand1: PathBuf,
            ws1_cand2: PathBuf,
            active_scans: AtomicUsize,
            peak_concurrency: AtomicUsize,
            started_gens: Mutex<Vec<u64>>,
            inspected_paths: Mutex<Vec<(u64, PathBuf)>>,
            cand1_cancelled: AtomicBool,
            entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }

        impl ResumeScanTestHooks for CancelRaceHook {
            fn on_scan_start(&self, generation: u64, dir: &std::path::Path) {
                let active = self.active_scans.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak_concurrency.fetch_max(active, Ordering::SeqCst);
                self.started_gens.lock().unwrap().push(generation);
                let _ = dir;
            }

            fn on_scan_finish(&self, _generation: u64, _dir: &std::path::Path) {
                self.active_scans.fetch_sub(1, Ordering::SeqCst);
            }

            fn on_list_dir(&self, dir: &std::path::Path) -> Option<std::io::Result<Vec<PathBuf>>> {
                if dir == self.ws1_dir {
                    Some(Ok(vec![self.ws1_cand1.clone(), self.ws1_cand2.clone()]))
                } else {
                    None
                }
            }

            fn on_cancel_poll(&self, generation: u64, path: &std::path::Path) {
                if path == self.ws1_cand1 && generation == 1 {
                    if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release_rx.lock().unwrap().take() {
                        let _ = rx.recv();
                    }
                }
            }

            fn on_before_inspect_candidate(
                &self,
                generation: u64,
                path: &std::path::Path,
                _should_cancel: &dyn Fn() -> bool,
            ) {
                self.inspected_paths
                    .lock()
                    .unwrap()
                    .push((generation, path.to_path_buf()));
            }

            fn on_after_inspect_candidate(
                &self,
                _generation: u64,
                path: &std::path::Path,
                cancelled: bool,
            ) {
                if path == self.ws1_cand1 && cancelled {
                    self.cand1_cancelled.store(true, Ordering::SeqCst);
                }
            }
        }

        let ws1 = tempfile::tempdir().unwrap();
        let ws1_current = ws1
            .path()
            .join("17000000-0000-7000-8000-000000000099.jsonl");
        let ws1_cand1 = ws1
            .path()
            .join("17000000-0000-7000-8000-000000000010.jsonl");
        let ws1_cand2 = ws1
            .path()
            .join("17000000-0000-7000-8000-000000000020.jsonl");
        for (p, text) in [
            (&ws1_current, "ws1 current"),
            (&ws1_cand1, "ws1 cand1"),
            (&ws1_cand2, "ws1 cand2"),
        ] {
            write_picker_session(
                p,
                "11111111111111111111111111111111",
                Some(protocol::SessionCreationSource::Interactive),
                &[plain_user(text)],
                &[],
                None,
            );
        }

        let ws2 = tempfile::tempdir().unwrap();
        let ws2_current = ws2
            .path()
            .join("17000000-0000-7000-8000-000000000199.jsonl");
        let ws2_cand = ws2
            .path()
            .join("17000000-0000-7000-8000-000000000110.jsonl");
        for (p, text) in [
            (&ws2_current, "ws2 current"),
            (&ws2_cand, "ws2 latest session"),
        ] {
            write_picker_session(
                p,
                "22222222222222222222222222222222",
                Some(protocol::SessionCreationSource::Interactive),
                &[plain_user(text)],
                &[],
                None,
            );
        }

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let hook = Arc::new(CancelRaceHook {
            ws1_dir: ws1.path().to_path_buf(),
            ws1_cand1: ws1_cand1.clone(),
            ws1_cand2: ws1_cand2.clone(),
            active_scans: AtomicUsize::new(0),
            peak_concurrency: AtomicUsize::new(0),
            started_gens: Mutex::new(Vec::new()),
            inspected_paths: Mutex::new(Vec::new()),
            cand1_cancelled: AtomicBool::new(false),
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
        });

        let mut rt = runtime_at(&ws1_current);
        rt.handle = spawn_idle_handle_at(ws1_current.clone());
        rt.set_resume_scan_test_hooks(Some(hook.clone()));
        let mut view = TuiView::headless_for_test(90, 24);

        // Request 1 (gen 1) starts and blocks inside ws1_cand1.
        assert!(open_session_picker(&mut rt, &mut view));
        tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
            .await
            .unwrap();

        // Close, reopen (intermediate request), close, switch workspace, reopen (latest request).
        assert!(view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
            ))
            .is_none());
        rt.sync_resume_overlay_open(&view);
        assert!(open_session_picker(&mut rt, &mut view));
        assert!(view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
            ))
            .is_none());
        rt.sync_resume_overlay_open(&view);
        rt.handle = spawn_idle_handle_at(ws2_current.clone());
        assert!(open_session_picker(&mut rt, &mut view));
        let latest_gen = rt.resume_scan_generation;

        // Release blocked candidate 1 read; gen 1 cancels cleanly without reading cand2,
        // intermediate request never runs, and latest_gen runs for ws2.
        release_tx.send(()).unwrap();
        pump_resume_events(&mut rt, &mut view, true).await;
        view.draw().unwrap();

        assert_eq!(hook.peak_concurrency.load(Ordering::SeqCst), 1);
        assert!(hook.cand1_cancelled.load(Ordering::SeqCst));
        let started = hook.started_gens.lock().unwrap().clone();
        assert_eq!(started, vec![1, latest_gen]);
        let inspected = hook.inspected_paths.lock().unwrap().clone();
        assert!(!inspected.iter().any(|(_, p)| p == &ws1_cand2));
        let rendered = view.test_backend().to_string();
        assert!(rendered.contains("ws2 latest session"), "{rendered}");
        assert!(!rendered.contains("ws1 cand1"), "{rendered}");
    }

    #[tokio::test]
    async fn resume_directory_error_is_distinct_from_empty_and_unreadable() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Top-level directory enumeration error.
        let not_a_dir = dir.path().join("not_a_dir");
        std::fs::write(&not_a_dir, "file").unwrap();
        let bad_current = not_a_dir.join("17000000-0000-7000-8000-000000000099.jsonl");
        let mut rt_err = runtime_at(&bad_current);
        rt_err.handle = spawn_idle_handle_at(bad_current);
        let mut view_err = TuiView::headless_for_test(90, 24);
        assert!(open_session_picker(&mut rt_err, &mut view_err));
        pump_resume_events(&mut rt_err, &mut view_err, true).await;
        view_err.draw().unwrap();
        let err_screen = view_err.test_backend().to_string();
        assert!(
            err_screen.contains("Could not read sessions"),
            "{err_screen}"
        );
        assert!(!err_screen.contains("No other sessions"), "{err_screen}");

        // 2. Normal empty workspace.
        let empty_dir = dir.path().join("empty_ws");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let empty_current = empty_dir.join("17000000-0000-7000-8000-000000000099.jsonl");
        let mut rt_empty = runtime_at(&empty_current);
        rt_empty.handle = spawn_idle_handle_at(empty_current);
        let mut view_empty = TuiView::headless_for_test(90, 24);
        assert!(open_session_picker(&mut rt_empty, &mut view_empty));
        pump_resume_events(&mut rt_empty, &mut view_empty, true).await;
        view_empty.draw().unwrap();
        let empty_screen = view_empty.test_backend().to_string();
        assert!(empty_screen.contains("No other sessions"), "{empty_screen}");
        assert!(
            !empty_screen.contains("Could not read sessions"),
            "{empty_screen}"
        );
        assert!(!empty_screen.contains("unreadable"), "{empty_screen}");

        // 3. Partial unreadable session alongside valid session.
        let partial_dir = dir.path().join("partial_ws");
        std::fs::create_dir_all(&partial_dir).unwrap();
        let partial_current = partial_dir.join("17000000-0000-7000-8000-000000000099.jsonl");
        let valid = partial_dir.join("17000000-0000-7000-8000-000000000001.jsonl");
        let corrupt = partial_dir.join("17000000-0000-7000-8000-000000000002.jsonl");
        write_picker_session(
            &valid,
            "11111111111111111111111111111111",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("valid readable session")],
            &[],
            None,
        );
        write_picker_session(
            &corrupt,
            "22222222222222222222222222222222",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("corrupt session")],
            &[],
            Some(br#"{"type":"user","content":"torn"#),
        );
        let mut rt_partial = runtime_at(&partial_current);
        rt_partial.handle = spawn_idle_handle_at(partial_current);
        let mut view_partial = RecordingView::with_inner(TuiView::headless_for_test(90, 24));
        view_partial.hosted = true;
        assert!(open_session_picker(&mut rt_partial, &mut view_partial));
        pump_resume_events(&mut rt_partial, &mut view_partial, true).await;
        view_partial.inner.draw().unwrap();
        let partial_screen = view_partial.inner.test_backend().to_string();
        assert!(
            partial_screen.contains("valid readable session"),
            "{partial_screen}"
        );
        assert!(
            !partial_screen.contains("Could not read sessions"),
            "{partial_screen}"
        );
        assert!(
            partial_screen.contains("unreadable")
                || view_partial
                    .toasts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|t| t.contains("1") && t.contains("unreadable")),
            "{partial_screen}"
        );
    }

    #[tokio::test]
    async fn transcript_preview_includes_record_crossing_tail_window() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir
            .path()
            .join("17000000-0000-7000-8000-000000000099.jsonl");
        let long_path = dir
            .path()
            .join("17000000-0000-7000-8000-000000000010.jsonl");
        let mut big_prompt = "x".repeat(chat::TRANSCRIPT_PREVIEW_SCAN_BYTES + 256 * 1024);
        big_prompt.push('\n');
        for i in 1..=10 {
            big_prompt.push_str(&format!("crossing-line-{i:02}\n"));
        }
        write_picker_session(
            &long_path,
            "11111111111111111111111111111111",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user(&big_prompt)],
            &[],
            None,
        );

        let mut rt = runtime_at(&current);
        rt.handle = spawn_idle_handle_at(current);
        let mut view = TuiView::headless_for_test(90, 28);
        assert!(open_session_picker(&mut rt, &mut view));
        pump_resume_events(&mut rt, &mut view, true).await;

        let req_ev = view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            ))
            .expect("Right emits LoadResumePreview");
        rt.dispatch_input(req_ev, &mut view).await;
        let preview_ev = timeout(Duration::from_secs(5), rt.resume_preview_rx.recv())
            .await
            .unwrap()
            .unwrap();
        rt.handle_resume_preview_event(preview_ev, &mut view);
        view.draw().unwrap();
        let rendered = view.test_backend().to_string();
        assert!(rendered.contains("crossing-line-10"), "{rendered}");
        assert!(rendered.contains("crossing-line-05"), "{rendered}");
        assert!(!rendered.contains("crossing-line-04"), "{rendered}");
    }

    #[tokio::test]
    async fn resume_picker_end_to_end_tabs_preview_delete_rescan_and_draft() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir
            .path()
            .join("17000000-0000-7000-8000-000000000099.jsonl");
        let s1 = dir
            .path()
            .join("17000000-0000-7000-8000-000000000010.jsonl");
        let s2 = dir
            .path()
            .join("17000000-0000-7000-8000-000000000020.jsonl");
        let h1 = dir
            .path()
            .join("17000000-0000-7000-8000-000000000030.jsonl");
        write_picker_session(
            &s1,
            "11111111111111111111111111111111",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("alpha interactive")],
            &[],
            None,
        );
        write_picker_session(
            &s2,
            "22222222222222222222222222222222",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("beta interactive")],
            &[],
            None,
        );
        write_picker_session(
            &h1,
            "33333333333333333333333333333333",
            Some(protocol::SessionCreationSource::Headless),
            &[plain_user("gamma headless")],
            &[],
            None,
        );
        let base = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        set_mtime(&s1, base);
        set_mtime(&s2, base + Duration::from_secs(10));
        set_mtime(&h1, base + Duration::from_secs(20));

        let mut rt = runtime_at(&current);
        rt.handle = spawn_idle_handle_at(current);
        let mut view = TuiView::headless_for_test(90, 28);
        view.set_input("draft kept");
        assert!(open_session_picker(&mut rt, &mut view));
        assert_eq!(view.input_text(), "draft kept");
        pump_resume_events(&mut rt, &mut view, true).await;
        view.draw().unwrap();

        // Expand then collapse, confirm delete rescans, Enter resumes, Esc closes without wiping draft.
        let req_ev = view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            ))
            .unwrap();
        rt.dispatch_input(req_ev, &mut view).await;
        let preview_ev = timeout(Duration::from_secs(5), rt.resume_preview_rx.recv())
            .await
            .unwrap()
            .unwrap();
        rt.handle_resume_preview_event(preview_ev, &mut view);
        view.draw().unwrap();
        assert!(view.test_backend().to_string().contains("beta interactive"));
        assert!(view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)
            ))
            .is_none());

        // Delete top interactive session (s2) -> triggers rescan.
        assert!(view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)
            ))
            .is_none());
        view.draw().unwrap();
        let del_ev = view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            ))
            .expect("Delete then y emits DeleteListedSession");
        rt.dispatch_input(del_ev, &mut view).await;
        pump_resume_events(&mut rt, &mut view, true).await;
        assert!(!s2.exists());
        view.draw().unwrap();
        let after_del = view.test_backend().to_string();
        assert!(!after_del.contains("beta interactive"), "{after_del}");
        assert!(after_del.contains("alpha interactive"), "{after_del}");

        // Tab to Headless and Enter resumes h1.
        assert!(view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)
            ))
            .is_none());
        view.draw().unwrap();
        assert!(view.test_backend().to_string().contains("gamma headless"));
        assert!(matches!(
            view.handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
            )),
            Some(InputEvent::ResumeSession(path)) if path == h1
        ));
        assert_eq!(view.input_text(), "draft kept");
    }

    #[tokio::test]
    async fn rescan_resume_picker_skips_scan_when_overlay_is_closed() {
        use crate::session_ui::ResumeScanTestHooks;

        struct CountScansHook {
            starts: AtomicUsize,
        }

        impl ResumeScanTestHooks for CountScansHook {
            fn on_scan_start(&self, _generation: u64, _dir: &std::path::Path) {
                self.starts.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let current = dir
            .path()
            .join("17000000-0000-7000-8000-000000000001.jsonl");
        let corrupt = dir
            .path()
            .join("17000000-0000-7000-8000-000000000002.jsonl");
        write_picker_session(
            &current,
            "00000000000000000000000000000000",
            Some(protocol::SessionCreationSource::Interactive),
            &[plain_user("current")],
            &[],
            None,
        );
        std::fs::write(&corrupt, "{\"schema_version\":4}\nnot-json\n").unwrap();

        let hook = Arc::new(CountScansHook {
            starts: AtomicUsize::new(0),
        });
        let mut rt = runtime_at(&current);
        rt.set_resume_scan_test_hooks(Some(hook.clone()));
        let mut view = TuiView::headless_for_test(90, 24);
        assert!(open_session_picker(&mut rt, &mut view));
        assert!(view.overlay_open(OverlayKind::Resume));

        // User closes the Resume overlay before a delete completes and invokes rescan.
        assert!(view
            .handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
            ))
            .is_none());
        assert!(!view.overlay_open(OverlayKind::Resume));

        let starts_before = hook.starts.load(Ordering::SeqCst);
        let gen_before = rt.resume_scan_generation;
        rt.rescan_resume_picker(&mut view);
        tokio::time::sleep(Duration::from_millis(50)).await;
        while let Ok(ev) = rt.resume_scan_rx.try_recv() {
            rt.handle_resume_scan_event(ev, &mut view);
        }

        assert_eq!(hook.starts.load(Ordering::SeqCst), starts_before);
        assert_eq!(rt.resume_scan_generation, gen_before.saturating_add(1));
        assert!(!rt.resume_overlay_active);
        assert!(!view.overlay_open(OverlayKind::Resume));
        view.draw().unwrap();
        assert!(!view.test_backend().to_string().contains("unreadable"));
    }

    #[test]
    fn entry_from_scan_meta_returns_none_for_vanished_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir
            .path()
            .join("17000000-0000-7000-8000-000000000099.jsonl");
        let meta = chat::SessionPickerMeta {
            last_turn: None,
            title: "Vanished session".into(),
            created_at: None,
            git_branch: None,
            creation_source: Some(protocol::SessionCreationSource::Interactive),
        };
        let entry =
            crate::session_ui::entry_from_scan_meta(missing, meta, std::time::SystemTime::now());
        assert!(entry.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changes_turn_id_tracking_parent_name_and_stale_rejection() {
        use crate::session_ui::resolve_parent_session_name;
        use crate::tui::ChangesTurnScope;
        use tools::{ChangesAvailability, FileChangeSnapshot, FileChangeStatus, TurnDiffSnapshot};

        // 1-6: Turn ID state machine, reverse-order events, stale snapshot rejection, and bind_changes reset.
        let mut view = TuiView::headless_for_test(90, 24);
        assert_eq!(view.changes_turn_scope(), ChangesTurnScope::None);
        assert!(!view.changes_loading_for_new_turn());
        assert_eq!(view.bound_changes_parent_name, None);

        view.bind_changes("parent-1");
        view.set_changes_parent_name(Some("Stale title"));
        assert_eq!(
            view.bound_changes_parent_name.as_deref(),
            Some("Stale title")
        );

        // Turn 1 starts, completes with Ready snapshot, then ends.
        view.apply_event(&SessionEvent::PromptStarted {
            prompt_id: "turn-1".into(),
            text: "First task".into(),
            skill_name: None,
        });
        assert_eq!(view.changes_turn_scope(), ChangesTurnScope::CurrentTurn);
        assert!(view.changes_loading_for_new_turn());

        let turn1_snap = TurnDiffSnapshot {
            parent_session_id: "parent-1".into(),
            turn_id: Some("turn-1".into()),
            revision: 2,
            availability: ChangesAvailability::Ready,
            files: vec![FileChangeSnapshot {
                path: "src/lib.rs".into(),
                status: FileChangeStatus::Modified,
                additions: Some(4),
                deletions: Some(1),
            }],
        };
        view.set_changes(&turn1_snap);
        assert!(!view.changes_loading_for_new_turn());
        assert_eq!(view.changes_turn_scope(), ChangesTurnScope::CurrentTurn);

        view.apply_event(&SessionEvent::TurnEnded {
            report: None,
            prompt_id: "turn-1".into(),
            outcome: TurnOutcome::Completed {
                final_text: "done".into(),
            },
        });
        assert_eq!(
            view.changes_turn_scope(),
            ChangesTurnScope::LastCompletedTurn
        );
        assert!(!view.changes_loading_for_new_turn());

        // Turn 2 starts before turn-2 snapshot arrives -> loading becomes true while scope is CurrentTurn.
        view.apply_event(&SessionEvent::PromptStarted {
            prompt_id: "turn-2".into(),
            text: "Second task".into(),
            skill_name: None,
        });
        assert!(view.changes_loading_for_new_turn());
        assert_eq!(view.changes_turn_scope(), ChangesTurnScope::CurrentTurn);

        // Turn 2 snapshot arrives -> loading becomes false.
        view.set_changes(&TurnDiffSnapshot {
            parent_session_id: "parent-1".into(),
            turn_id: Some("turn-2".into()),
            revision: 3,
            availability: ChangesAvailability::Ready,
            files: Vec::new(),
        });
        assert!(!view.changes_loading_for_new_turn());
        assert_eq!(view.changes_turn_scope(), ChangesTurnScope::CurrentTurn);

        // Error also clears active_parent_turn_id back to LastCompletedTurn.
        view.apply_event(&SessionEvent::Error {
            message: "transient".into(),
        });
        assert_eq!(
            view.changes_turn_scope(),
            ChangesTurnScope::LastCompletedTurn
        );
        assert!(!view.changes_loading_for_new_turn());

        // Reverse order: turn-3 snapshot arrives before BackgroundWakeStarted { turn_id: "turn-3" }.
        view.set_changes(&TurnDiffSnapshot {
            parent_session_id: "parent-1".into(),
            turn_id: Some("turn-3".into()),
            revision: 4,
            availability: ChangesAvailability::Ready,
            files: Vec::new(),
        });
        assert!(!view.changes_loading_for_new_turn());
        assert_eq!(
            view.changes_turn_scope(),
            ChangesTurnScope::LastCompletedTurn
        );
        view.apply_event(&SessionEvent::BackgroundWakeStarted {
            turn_id: "turn-3".into(),
            task_ids: vec!["task-1".into()],
        });
        assert!(!view.changes_loading_for_new_turn());
        assert_eq!(view.changes_turn_scope(), ChangesTurnScope::CurrentTurn);

        // Stale snapshot rejection: lower revision or mismatched parent_session_id is dropped.
        view.set_changes(&TurnDiffSnapshot {
            parent_session_id: "parent-1".into(),
            turn_id: Some("turn-1".into()),
            revision: 2,
            availability: ChangesAvailability::Unavailable,
            files: Vec::new(),
        });
        assert_eq!(view.changes_turn_scope(), ChangesTurnScope::CurrentTurn);
        assert!(!view.changes_loading_for_new_turn());
        view.set_changes(&TurnDiffSnapshot {
            parent_session_id: "other-parent".into(),
            turn_id: Some("other-turn".into()),
            revision: 99,
            availability: ChangesAvailability::Unavailable,
            files: Vec::new(),
        });
        assert!(!view.changes_loading_for_new_turn());

        // Switching session via bind_changes resets active_parent_turn_id, changes to Loading, and parent name.
        view.bind_changes("parent-2");
        assert_eq!(view.changes_turn_scope(), ChangesTurnScope::None);
        assert!(!view.changes_loading_for_new_turn());
        assert_eq!(view.bound_changes_parent_name, None);

        // 7a: resolve_parent_session_name priority: manual rename > first valid user turn > None.
        let env_item = ConversationItem::user(format!(
            "{}\n  <cwd>/tmp</cwd>\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        let image_only_user = ConversationItem::User(protocol::UserItem {
            client_message: None,
            content: "  \n ".into(),
            images: vec![ImageRef::path("img.png")],
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: false,
            user_authored_text: None,
        });
        assert_eq!(
            resolve_parent_session_name(&[
                ConversationItem::system("sys"),
                env_item.clone(),
                ConversationItem::user("   \t\n "),
                image_only_user.clone(),
            ]),
            None
        );

        let long_prompt = format!("  {}  ", "a".repeat(chat::SESSION_PREVIEW_TITLE_CHARS + 10));
        assert_eq!(
            resolve_parent_session_name(&[
                ConversationItem::system("sys"),
                env_item.clone(),
                image_only_user.clone(),
                ConversationItem::user(long_prompt),
                ConversationItem::SessionMeta(SessionMetaItem {
                    title: None,
                    manual: false,
                    creation_source: Some(protocol::SessionCreationSource::Interactive),
                }),
                ConversationItem::SessionMeta(SessionMetaItem {
                    title: Some("Auto generated".into()),
                    manual: false,
                    creation_source: None,
                }),
            ]),
            Some("a".repeat(chat::SESSION_PREVIEW_TITLE_CHARS))
        );

        assert_eq!(
            resolve_parent_session_name(&[
                ConversationItem::user("Fix login bug"),
                ConversationItem::SessionMeta(SessionMetaItem {
                    title: Some("  Release prep  ".into()),
                    manual: true,
                    creation_source: None,
                }),
                ConversationItem::SessionMeta(SessionMetaItem {
                    title: None,
                    manual: false,
                    creation_source: Some(protocol::SessionCreationSource::Interactive),
                }),
            ]),
            Some("Release prep".into())
        );

        assert_eq!(
            resolve_parent_session_name(&[
                ConversationItem::user("Fix login bug"),
                ConversationItem::SessionMeta(SessionMetaItem {
                    title: Some("Release prep".into()),
                    manual: true,
                    creation_source: None,
                }),
                ConversationItem::SessionMeta(SessionMetaItem {
                    title: None,
                    manual: false,
                    creation_source: None,
                }),
            ]),
            Some("Fix login bug".into())
        );

        // 7b: Live session loop updates bound_changes_parent_name on first user turn, /rename, and /rename --reset,
        // and routes /changes and /changes extra cleanly.
        let (handle, _cwd) = spawn_scripted(
            vec![completed_text("ok")],
            Arc::new(AtomicPermission::deny_by_default()),
        )
        .await;
        let events = handle.subscribe().unwrap();
        let (permission, asks_rx) = InteractivePermission::pair();
        let (input_tx, input_rx) = input_event_channel();
        let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
        let shared_tui = Arc::new(Mutex::new(TuiView::headless_for_test(90, 24)));
        let mut view = RecordingView::with_inner(SharedTuiView(Arc::clone(&shared_tui)));
        let systems = view.systems.clone();
        let turn_ended = view.turn_ended.clone();

        let ui = tokio::spawn(async move {
            run_session_loop_with_factory(
                handle,
                events,
                permission,
                asks_rx,
                input_rx,
                None,
                None,
                test_sampler_config(),
                test_wiring(),
                factory,
                &mut view,
            )
            .await
        });

        assert_eq!(shared_tui.lock().unwrap().bound_changes_parent_name, None);

        input_tx
            .send(InputEvent::Line("  Fix   login\nbug  ".into()))
            .unwrap();
        timeout(Duration::from_secs(3), async {
            while turn_ended.load(Ordering::SeqCst) < 1 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("first turn should complete");
        assert_eq!(
            shared_tui
                .lock()
                .unwrap()
                .bound_changes_parent_name
                .as_deref(),
            Some("Fix login bug")
        );

        input_tx
            .send(InputEvent::Line("/rename Release prep".into()))
            .unwrap();
        wait_for_recorded(&systems, "renamed").await;
        assert_eq!(
            shared_tui
                .lock()
                .unwrap()
                .bound_changes_parent_name
                .as_deref(),
            Some("Release prep")
        );

        input_tx
            .send(InputEvent::Line("/rename --reset".into()))
            .unwrap();
        wait_for_recorded(
            &systems,
            "title reset; auto-generating a title requires a small model (/model --small <model>)",
        )
        .await;
        assert_eq!(
            shared_tui
                .lock()
                .unwrap()
                .bound_changes_parent_name
                .as_deref(),
            Some("Fix login bug")
        );

        input_tx
            .send(InputEvent::Line("/changes extra".into()))
            .unwrap();
        wait_for_recorded(&systems, "invalid usage for /changes; usage: /changes").await;

        input_tx.send(InputEvent::Line("/changes".into())).unwrap();
        timeout(Duration::from_secs(2), async {
            while !shared_tui
                .lock()
                .unwrap()
                .overlay_open(OverlayKind::Changes)
            {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("/changes must host OverlayKind::Changes on TuiView");
        assert_eq!(
            shared_tui
                .lock()
                .unwrap()
                .overlay(OverlayCommand::Close(OverlayKind::Changes)),
            OverlayAck::Hosted
        );
        assert!(!shared_tui
            .lock()
            .unwrap()
            .overlay_open(OverlayKind::Changes));

        input_tx.send(InputEvent::OpenChanges).unwrap();
        timeout(Duration::from_secs(2), async {
            while !shared_tui
                .lock()
                .unwrap()
                .overlay_open(OverlayKind::Changes)
            {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("InputEvent::OpenChanges must route to open_changes_overlay_or_text");
        assert_eq!(
            shared_tui
                .lock()
                .unwrap()
                .overlay(OverlayCommand::Close(OverlayKind::Changes)),
            OverlayAck::Hosted
        );

        // Subagent composer /changes and /changes extra handling.
        {
            let mut tui = shared_tui.lock().unwrap();
            tui.set_subagents(&[tools::AgentSnapshot {
                root_session_id: "root".into(),
                session_id: "child-1".into(),
                parent_session_id: "root".into(),
                canonical_path: "/root/child-1".into(),
                task_name: "worker".into(),
                role_name: "default".into(),
                status: tools::AgentStatus::Running,
                resident: true,
                resumable: true,
                last_turn_id: None,
                active_turn_id: None,
                message: None,
                result_truncated: false,
                session_path: None,
                reload_failure: None,
                task_line: None,
                activity_name: None,
                activity_summary: None,
                segment_started_at: None,
                segment_elapsed_ms: None,
                waiting_for_approval: false,
            }]);
            assert!(!tui.overlay_open(OverlayKind::Changes));
            tui.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
            let _ = tui.handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::from(KeyCode::Enter),
            ));
            let _ = tui.draw();
            assert_eq!(tui.active_subagent_path(), Some("/root/child-1"));

            tui.set_input("/changes extra");
            let bad = tui.handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            ));
            assert!(bad.is_none());
            assert_eq!(tui.input_text(), "/changes extra");
            assert_eq!(tui.active_subagent_path(), Some("/root/child-1"));
            assert_eq!(
                tui.toast.as_ref().map(|t| t.text.as_str()),
                Some("Usage: /changes")
            );

            tui.set_input("/changes");
            let open = tui.handle_crossterm(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            ));
            assert_eq!(open, Some(InputEvent::OpenChanges));
            assert!(tui.input_is_empty());
            assert_eq!(tui.active_subagent_path(), Some("/root/child-1"));
        }

        input_tx.send(InputEvent::Line("/exit".into())).unwrap();
        let code = timeout(Duration::from_secs(3), ui)
            .await
            .expect("ui should finish")
            .expect("ui task");
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn changes_shadows_user_skill_without_and_with_images_in_main_composer() {
        let (mut rt, mut cmd_rx) = runtime_with_mailbox();
        let mut changes_skill = review_skill();
        changes_skill.name = "changes".into();
        changes_skill.description = "User changes skill".into();
        rt.skills_cache = vec![changes_skill];
        assert!(
            crate::tui::skill_slash_entries(&rt.skills_cache).is_empty(),
            "user skill named `changes` must be shadowed in slash entries"
        );

        let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
        view.hosted = true;

        // Without images: main composer `/changes` routes to TUI `/changes` rather than the skill.
        view.inner.input.insert_str("/changes");
        view.inner.draw().expect("paint /changes before Enter");
        let plain_event = view
            .inner
            .handle_crossterm(enter_key())
            .expect("plain /changes submit");
        assert_eq!(plain_event, InputEvent::Line("/changes".into()));
        rt.dispatch_input(plain_event, &mut view).await;
        assert!(
            cmd_rx.try_recv().is_err(),
            "/changes without images must not invoke the user `changes` skill"
        );
        assert!(
            view.overlay_open(OverlayKind::Changes),
            "plain /changes should host OverlayKind::Changes"
        );
        assert_eq!(
            view.overlay(OverlayCommand::Close(OverlayKind::Changes)),
            OverlayAck::Hosted
        );

        // Unhosted view still falls back to system text summary.
        let mut null_view = RecordingView::new();
        rt.dispatch_input(InputEvent::Line("/changes".into()), &mut null_view)
            .await;
        assert!(
            null_view
                .systems
                .lock()
                .unwrap()
                .iter()
                .any(|line| line == "Turn changes unavailable"),
            "unhosted /changes should fall back to text summary"
        );

        // With image attachment via ComposerSubmit: `/changes` rejects images and never invokes skill or model prompt.
        view.inner.input.insert_str("/changes ");
        assert!(view
            .inner
            .input
            .insert_image(protocol::ImageRef::path("/tmp/a.png")));
        let image_event = view
            .inner
            .handle_crossterm(enter_key())
            .expect("image /changes submit");
        assert!(matches!(
            image_event,
            InputEvent::ComposerSubmit(ref submission)
                if submission.command_text == "/changes" && submission.image_spans.len() == 1
        ));
        rt.dispatch_input(image_event, &mut view).await;
        assert!(
            cmd_rx.try_recv().is_err(),
            "/changes with image attachment must not invoke the `changes` skill or send a prompt"
        );
        assert!(
            view.toasts
                .lock()
                .unwrap()
                .iter()
                .any(|toast| toast == "This command does not accept images"),
            "toasts={:?}",
            *view.toasts.lock().unwrap()
        );

        // With image attachment via SteerSubmit and extra args: still rejects images cleanly.
        let mut tui = TuiView::headless_for_test(80, 24);
        tui.input.insert_str("/changes extra ");
        assert!(tui
            .input
            .insert_image(protocol::ImageRef::path("/tmp/b.png")));
        let steer_event = tui
            .handle_crossterm(ctrl_enter_key())
            .expect("steer /changes submit");
        assert!(matches!(steer_event, InputEvent::SteerSubmit));
        rt.dispatch_input(steer_event, &mut tui).await;
        assert!(
            cmd_rx.try_recv().is_err(),
            "/changes extra with image via SteerSubmit must not invoke skill or send prompt"
        );
        assert_eq!(
            tui.toast.as_ref().map(|t| t.text.as_str()),
            Some("This command does not accept images")
        );

        // Even when no `changes` skill is loaded, `/changes` with images rejects images instead of prompting the model.
        rt.skills_cache.clear();
        tui.toast = None;
        tui.input.insert_str("/changes ");
        assert!(tui
            .input
            .insert_image(protocol::ImageRef::path("/tmp/c.png")));
        let no_skill_event = tui
            .handle_crossterm(enter_key())
            .expect("no-skill image /changes submit");
        rt.dispatch_input(no_skill_event, &mut tui).await;
        assert!(
            cmd_rx.try_recv().is_err(),
            "/changes with images must not fall through to send_image_prompt"
        );
        assert_eq!(
            tui.toast.as_ref().map(|t| t.text.as_str()),
            Some("This command does not accept images")
        );
    }

    #[tokio::test]
    async fn changes_with_images_rejected_in_focused_subagent_composer() {
        let (mut rt, mut cmd_rx) = runtime_with_mailbox();
        let mut changes_skill = review_skill();
        changes_skill.name = "changes".into();
        changes_skill.description = "User changes skill".into();
        rt.skills_cache = vec![changes_skill];

        let mut tui = TuiView::headless_for_test(90, 24);
        tui.set_skill_slash_entries(&crate::tui::skill_slash_entries(&rt.skills_cache));
        tui.set_subagents(&[tools::AgentSnapshot {
            root_session_id: "root".into(),
            session_id: "child-1".into(),
            parent_session_id: "root".into(),
            canonical_path: "/root/child-1".into(),
            task_name: "worker".into(),
            role_name: "default".into(),
            status: tools::AgentStatus::Running,
            resident: true,
            resumable: true,
            last_turn_id: None,
            active_turn_id: None,
            message: None,
            result_truncated: false,
            session_path: None,
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            segment_elapsed_ms: None,
            waiting_for_approval: false,
        }]);
        tui.overlay(OverlayCommand::Open(OverlayOpen::Subagents));
        assert!(tui.handle_crossterm(enter_key()).is_none());
        tui.draw().unwrap();
        assert_eq!(tui.active_subagent_path(), Some("/root/child-1"));
        assert!(tui.composer_has_focus());

        tui.set_input("/changes ");
        assert!(tui
            .input
            .insert_image(protocol::ImageRef::path("/tmp/subagent-changes.png")));
        let draft_before = tui.input_text();
        let cursor_before = tui.input.cursor();

        // Enter submit in focused subagent composer routes through submit_subagent_composer.
        let event = tui.handle_crossterm(enter_key());
        assert!(event.is_none(), "expected None, got {event:?}");
        assert_eq!(
            tui.toast.as_ref().map(|t| t.text.as_str()),
            Some("This command does not accept images")
        );
        assert_eq!(tui.input_text(), draft_before);
        assert_eq!(tui.input.cursor(), cursor_before);
        assert_eq!(tui.input.image_spans().len(), 1);
        assert_eq!(tui.active_subagent_path(), Some("/root/child-1"));
        assert!(tui.composer_has_focus());
        assert!(!tui.overlay_open(OverlayKind::Changes));
        assert!(
            cmd_rx.try_recv().is_err(),
            "/changes with image in subagent composer must not dispatch a skill or prompt request"
        );

        // Ctrl+Enter (steer path) with extra args and image also rejects via submit_subagent_composer.
        tui.toast = None;
        tui.set_input("/changes extra ");
        assert!(tui
            .input
            .insert_image(protocol::ImageRef::path("/tmp/subagent-changes-2.png")));
        let steer_draft = tui.input_text();
        let steer_cursor = tui.input.cursor();
        let steer_event = tui.handle_crossterm(ctrl_enter_key());
        assert!(steer_event.is_none(), "expected None, got {steer_event:?}");
        assert_eq!(
            tui.toast.as_ref().map(|t| t.text.as_str()),
            Some("This command does not accept images")
        );
        assert_eq!(tui.input_text(), steer_draft);
        assert_eq!(tui.input.cursor(), steer_cursor);
        assert_eq!(tui.input.image_spans().len(), 1);
        assert_eq!(tui.active_subagent_path(), Some("/root/child-1"));
        assert!(tui.composer_has_focus());
        assert!(!tui.overlay_open(OverlayKind::Changes));
        assert!(cmd_rx.try_recv().is_err());

        // Plain `/changes` without images emits InputEvent::OpenChanges and clears draft.
        tui.set_input("/changes");
        let open_event = tui.handle_crossterm(enter_key());
        assert_eq!(open_event, Some(InputEvent::OpenChanges));
        assert!(tui.input_is_empty());
        assert_eq!(tui.active_subagent_path(), Some("/root/child-1"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changes_turn_ended_clears_stale_parent_name_when_items_have_no_title() {
        let dir = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let handle = spawn_image_session(
            dir.path(),
            vec![ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("ok", vec![]),
                }],
            }],
        )
        .await;
        let events = handle.subscribe().unwrap();
        let (permission, asks_rx) = InteractivePermission::pair();
        let (input_tx, input_rx) = input_event_channel();
        let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
        let shared_tui = Arc::new(Mutex::new(TuiView::headless_for_test(90, 24)));
        let mut view = RecordingView::with_inner(SharedTuiView(Arc::clone(&shared_tui)));
        let turn_ended = view.turn_ended.clone();

        let ui = tokio::spawn(async move {
            run_session_loop_with_factory(
                handle,
                events,
                permission,
                asks_rx,
                input_rx,
                None,
                None,
                test_sampler_config(),
                test_wiring(),
                factory,
                &mut view,
            )
            .await
        });

        let submit = InputEvent::ComposerSubmit(crate::ui::Submission {
            text: "   ".into(),
            image_spans: vec![protocol::ImageSpan {
                id: "img-1".into(),
                start: 0,
                end: 0,
                placeholder: String::new(),
                image: protocol::ImageRef::path("/tmp/turn-ended-only.png"),
            }],
            command_text: String::new(),
        });
        input_tx.send(submit).unwrap();

        timeout(Duration::from_secs(3), started.notified())
            .await
            .expect("turn should start");

        // Inject a stale parent session name while the image-only turn is running;
        // TurnEnded must reset it back to None via sync_changes_parent_name_from_items.
        shared_tui
            .lock()
            .unwrap()
            .set_changes_parent_name(Some("Stale fallback"));
        release.notify_one();

        timeout(Duration::from_secs(3), async {
            loop {
                let done = turn_ended.load(Ordering::SeqCst) >= 1;
                let cleared = shared_tui
                    .lock()
                    .unwrap()
                    .bound_changes_parent_name
                    .is_none();
                if done && cleared {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("turn should finish and clear stale parent name");

        input_tx.send(InputEvent::Line("/exit".into())).unwrap();
        let code = timeout(Duration::from_secs(3), ui)
            .await
            .expect("ui should finish")
            .expect("ui task");
        assert_eq!(code, 0);
        assert_eq!(shared_tui.lock().unwrap().bound_changes_parent_name, None);
    }
}

struct PendingSwitchRequest {
    route_name: String,
    model_id: String,
    respond_to: tokio::sync::oneshot::Sender<Result<shell::RouteChange, String>>,
}

struct ModelSwitchLoopFixture {
    _dir: tempfile::TempDir,
    input_tx: InputEventSender,
    event_tx: shell::SessionEventSender,
    systems: Arc<Mutex<Vec<String>>>,
    toasts: Arc<Mutex<Vec<String>>>,
    cancelling: Arc<AtomicUsize>,
    turn_begun: Arc<AtomicUsize>,
    model_footers: ModelFooterLog,
    shared_tui: Arc<Mutex<TuiView>>,
    switch_requests: Arc<Mutex<std::collections::VecDeque<PendingSwitchRequest>>>,
    switch_notified: Arc<tokio::sync::Notify>,
    switch_count: Arc<AtomicUsize>,
    queued_prompts: Arc<Mutex<Vec<(String, shell::FollowUpRoute)>>>,
    cancel_notified: Arc<tokio::sync::Notify>,
    term_tx: TerminalEventSender,
    routes: Vec<shell::RouteSnapshot>,
    live_slot: Arc<Mutex<shell::RouteSnapshot>>,
    ui: tokio::task::JoinHandle<i32>,
    actor: tokio::task::JoinHandle<()>,
}

async fn wait_until<F: FnMut() -> bool>(mut pred: F, label: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !pred() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {label}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

impl ModelSwitchLoopFixture {
    async fn spawn() -> Self {
        Self::spawn_with_health_checks(None).await
    }

    async fn spawn_with_health_checks(
        health_checks: Option<mpsc::Sender<oneshot::Sender<bool>>>,
    ) -> Self {
        use clap::Parser;

        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config.toml");
        let toml = r#"
provider = "openai"
model = "gpt-5"

[[providers]]
id = "openai"
api = "chat_completions"
base_url = "https://api.example.com/v1"
api_key = "test-key"

[[providers.models]]
id = "gpt-5"
context_window = 128000
max_completion_tokens = 4096

[[providers.models]]
id = "gpt-5-mini"
context_window = 16384
max_completion_tokens = 1024

[[providers.models]]
id = "small-model"
context_window = 8192
max_completion_tokens = 1024

[[providers.models]]
id = "unknown-model"
model_discovery = false
"#;
        std::fs::write(&config_path, toml).expect("write config.toml");
        let cfg = crate::config::load_config(
            &crate::Cli::try_parse_from(["tandrio"]).expect("cli"),
            &crate::EnvSnapshot::default(),
            Some(toml),
        )
        .expect("load_config");
        let (startup, routes) = crate::route_snapshots(&cfg);
        let live_slot = Arc::new(Mutex::new(startup.clone()));

        let mut sampler = test_sampler_config();
        sampler.model = startup.model_id.clone();
        sampler.base_url = startup.endpoint.base_url.clone();
        sampler.context_window = startup.endpoint.context_window;
        sampler.max_completion_tokens = startup.endpoint.max_completion_tokens;

        let mut wiring = test_wiring()
            .with_route_catalog(routes.clone(), cfg.catalog.default_thinking_level)
            .with_route_slots(startup.clone(), Arc::clone(&live_slot))
            .with_active_route(startup);
        let route_memory = crate::session_ui::RouteMemory::install(&mut wiring, &sampler);
        let catalog = cfg.catalog;
        let (permission, asks_rx) = InteractivePermission::pair();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = shell::session_event_channel();
        let event_tx_keep = event_tx.clone();
        let handle = shell::SessionHandle::from_parts(
            cmd_tx,
            event_rx,
            "model-switch-ui-test".into(),
            dir.path().to_path_buf(),
            dir.path().join("session.jsonl"),
            Arc::new(AtomicPermission::allow_all()),
        );
        let events = handle.subscribe().expect("subscribe");

        let switch_requests = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let switch_notified = Arc::new(tokio::sync::Notify::new());
        let switch_count = Arc::new(AtomicUsize::new(0));
        let queued_prompts = Arc::new(Mutex::new(Vec::new()));
        let cancel_notified = Arc::new(tokio::sync::Notify::new());

        let actor_switches = Arc::clone(&switch_requests);
        // Each signal has one test consumer, which may not be waiting yet.
        let actor_switch_notify = Arc::clone(&switch_notified);
        let actor_switch_count = Arc::clone(&switch_count);
        let actor_prompts = Arc::clone(&queued_prompts);
        let actor_cancel_notify = Arc::clone(&cancel_notified);
        let actor_routes = routes.clone();
        let actor_live_slot = Arc::clone(&live_slot);

        let actor = tokio::spawn(async move {
            let _keep_events = event_tx_keep;
            let mut held_prompts: Vec<(
                String,
                String,
                Vec<protocol::ImageSpan>,
                tokio::sync::oneshot::Sender<shell::TurnOutcome>,
            )> = Vec::new();
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    SessionCommand::SamplingBlocked { respond_to } => {
                        if let Some(checks) = &health_checks {
                            checks
                                .try_send(respond_to)
                                .expect("one health check per receipt");
                        }
                    }
                    SessionCommand::ReadConfig { respond_to } => {
                        let route = actor_live_slot.lock().expect("live route").clone();
                        let _ = respond_to.send(shell::CommittedConfig {
                            revision: 0,
                            active_turn: None,
                            context_window: route.endpoint.context_window,
                            context_window_known: route.endpoint.context_window_overridden,
                            max_output: route.endpoint.max_completion_tokens,
                            route,
                            routes: actor_routes.clone(),
                            effort: None,
                            effort_auto: false,
                            mode: shell::PermissionMode::Default,
                            compact_threshold: 85,
                            unavailable_providers: Default::default(),
                        });
                    }
                    SessionCommand::SetRoute {
                        route_name,
                        model_id,
                        respond_to,
                    } => {
                        actor_switch_count.fetch_add(1, Ordering::SeqCst);
                        actor_switches
                            .lock()
                            .expect("switches")
                            .push_back(PendingSwitchRequest {
                                route_name,
                                model_id,
                                respond_to,
                            });
                        actor_switch_notify.notify_one();
                    }
                    SessionCommand::Prompt {
                        prompt_id,
                        text,
                        image_spans,
                        route,
                        respond_to,
                        accepted_to,
                        client_submission,
                    } => {
                        drop(client_submission);
                        if let Some(tx) = accepted_to {
                            let _ = tx.send(Err(chat::PromptInsertError::NotInserted));
                        }
                        actor_prompts
                            .lock()
                            .expect("prompts")
                            .push((text.clone(), route));
                        held_prompts.push((prompt_id, text, image_spans, respond_to));
                    }
                    SessionCommand::Cancel {
                        drop_queue,
                        quiet_drop,
                        respond_to,
                    } => {
                        assert!(drop_queue && quiet_drop, "expected quiet drop cancel");
                        let restored = held_prompts
                            .drain(..)
                            .map(|(prompt_id, text, image_spans, tx)| {
                                drop(tx);
                                shell::RestoredQueueItem {
                                    prompt_id,
                                    text,
                                    image_spans,
                                }
                            })
                            .collect();
                        let _ = respond_to.send(restored);
                        actor_cancel_notify.notify_one();
                    }
                    SessionCommand::ReplaceRoutes { respond_to, .. }
                    | SessionCommand::SetSmallModel { respond_to, .. } => {
                        let _ = respond_to.send(Ok(()));
                    }
                    SessionCommand::ConfirmShutdown { respond_to } => {
                        let _ = respond_to.send(Ok(()));
                        break;
                    }
                    SessionCommand::ConfirmShutdownWithReport { respond_to } => {
                        let _ = respond_to.send(Ok(tools::ShutdownCleanupReport::default()));
                        break;
                    }
                    SessionCommand::Shutdown => break,
                    _ => {}
                }
            }
        });

        let (input_tx, input_rx) = input_event_channel();
        let (term_tx, term_rx) = terminal_event_channel();
        let shared_tui = Arc::new(Mutex::new(TuiView::headless_for_test(100, 30)));
        let mut view = RecordingView::with_inner(SharedTuiView(Arc::clone(&shared_tui)));
        let systems = Arc::clone(&view.systems);
        let toasts = Arc::clone(&view.toasts);
        let cancelling = Arc::clone(&view.cancelling);
        let turn_begun = Arc::clone(&view.turn_begun);
        let model_footers = view.model_footers.clone();

        let factory = hanging_factory(Arc::new(AtomicUsize::new(0)));
        let live_threshold = Arc::new(AtomicU8::new(sampler.auto_compact_threshold_percent));
        let ui = tokio::spawn(async move {
            crate::session_ui::run_session_loop_with_max_turns(
                handle,
                events,
                permission,
                asks_rx,
                Some(input_rx),
                Some(term_rx),
                None,
                sampler,
                None,
                factory,
                Some(config_path),
                FollowUpBehavior::Queue,
                None,
                None,
                live_threshold,
                ThemePreference::Oscura,
                RunEditCards::Expanded,
                ShowTimestamps::On,
                route_memory,
                Some(catalog),
                None,
                crate::config::WorktreeConfig::default(),
                Vec::new(),
                &mut view,
            )
            .await
        });

        wait_until(
            || {
                model_footers
                    .lock()
                    .expect("footers")
                    .last()
                    .is_some_and(|(id, _)| id == "gpt-5")
            },
            "initial model footer",
        )
        .await;

        Self {
            _dir: dir,
            input_tx,
            event_tx,
            systems,
            toasts,
            cancelling,
            turn_begun,
            model_footers,
            shared_tui,
            switch_requests,
            switch_notified,
            switch_count,
            queued_prompts,
            cancel_notified,
            term_tx,
            routes,
            live_slot,
            ui,
            actor,
        }
    }

    async fn next_switch(&self) -> PendingSwitchRequest {
        loop {
            let notified = self.switch_notified.notified();
            if let Some(req) = self.switch_requests.lock().expect("switches").pop_front() {
                return req;
            }
            timeout(Duration::from_secs(5), notified)
                .await
                .expect("SetRoute request");
        }
    }

    fn has_notice(&self, exact: &str) -> bool {
        self.toasts
            .lock()
            .expect("toasts")
            .iter()
            .any(|m| m == exact)
            || self
                .systems
                .lock()
                .expect("systems")
                .iter()
                .any(|m| m == exact)
    }

    fn notice_count(&self, exact: &str) -> usize {
        self.toasts
            .lock()
            .expect("toasts")
            .iter()
            .filter(|m| m.as_str() == exact)
            .count()
            + self
                .systems
                .lock()
                .expect("systems")
                .iter()
                .filter(|m| m.as_str() == exact)
                .count()
    }

    fn update_live_route(&self, model_id: &str) {
        let matched = self
            .routes
            .iter()
            .find(|r| r.model_id == model_id)
            .expect("route snapshot")
            .clone();
        *self.live_slot.lock().expect("live_slot") = matched;
    }

    async fn shutdown(self) {
        let _ = self.input_tx.send(InputEvent::Line("/exit".into()));
        let code = timeout(Duration::from_secs(5), self.ui)
            .await
            .expect("ui shutdown")
            .expect("ui task");
        assert_eq!(code, 0);
        let _ = timeout(Duration::from_secs(5), self.actor).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picker_closes_only_after_confirmed_switch_and_stays_open_on_error() {
    let fx = ModelSwitchLoopFixture::spawn().await;

    fx.input_tx.send(InputEvent::Line("/model".into())).unwrap();
    wait_until(
        || fx.shared_tui.lock().unwrap().overlays.model.is_some(),
        "model picker opens",
    )
    .await;

    let target_id = loop {
        let selected = fx
            .shared_tui
            .lock()
            .unwrap()
            .overlays
            .model
            .as_ref()
            .map(|m| m.entries[m.selected].model_id.clone())
            .expect("model overlay");
        if selected == "gpt-5-mini" {
            break selected;
        }
        let down = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Down,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(fx
            .shared_tui
            .lock()
            .unwrap()
            .handle_crossterm(down)
            .is_none());
    };
    assert_eq!(target_id, "gpt-5-mini");

    let submit_ev = fx
        .shared_tui
        .lock()
        .unwrap()
        .handle_crossterm(enter_key())
        .expect("picker submit emits /model");
    fx.input_tx.send(submit_ev).unwrap();

    let first_req = fx.next_switch().await;
    assert_eq!(first_req.route_name, "openai");
    assert_eq!(first_req.model_id, "gpt-5-mini");
    assert!(
        fx.shared_tui.lock().unwrap().overlays.model.is_some(),
        "picker must remain open while SetRoute is pending"
    );
    assert_eq!(
        fx.model_footers
            .lock()
            .unwrap()
            .last()
            .map(|(m, _)| m.as_str()),
        Some("gpt-5"),
        "footer must remain unchanged before switch confirmation"
    );

    let _ = first_req.respond_to.send(Err("upstream timeout".into()));

    wait_until(
        || fx.has_notice("model route change failed: upstream timeout. Use /model to check available routes."),
        "error notice and cleared UI op",
    )
    .await;
    assert!(
        fx.shared_tui.lock().unwrap().overlays.model.is_some(),
        "picker must stay open on ModelUnchanged error"
    );
    assert_eq!(
        fx.model_footers
            .lock()
            .unwrap()
            .last()
            .map(|(m, _)| m.as_str()),
        Some("gpt-5"),
        "footer must stay gpt-5 after failure"
    );

    let retry_ev = fx
        .shared_tui
        .lock()
        .unwrap()
        .handle_crossterm(enter_key())
        .expect("retry picker submit emits /model");
    fx.input_tx.send(retry_ev).unwrap();

    let second_req = fx.next_switch().await;
    fx.update_live_route("gpt-5-mini");
    let _ = second_req.respond_to.send(Ok(shell::RouteChange::Changed));

    wait_until(
        || {
            fx.shared_tui.lock().unwrap().overlays.model.is_none()
                && fx
                    .model_footers
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|(id, _)| id == "gpt-5-mini")
        },
        "picker closes and footer updates on confirmation",
    )
    .await;

    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_cancels_pending_switch_and_prompts_queue_while_switching() {
    let fx = ModelSwitchLoopFixture::spawn().await;

    fx.input_tx
        .send(InputEvent::Line("/model small-model".into()))
        .unwrap();
    let req = fx.next_switch().await;
    assert_eq!(req.model_id, "small-model");

    fx.input_tx
        .send(InputEvent::Line("queued mid-switch prompt".into()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        fx.queued_prompts.lock().unwrap().is_empty(),
        "input must remain in the route FIFO while confirmation is pending"
    );
    assert_eq!(
        fx.turn_begun.load(Ordering::SeqCst),
        0,
        "mid-switch queued prompt must not begin turn prematurely"
    );

    fx.term_tx
        .send(TerminalEventCapture::default().capture(
            crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('c'),
                crossterm::event::KeyModifiers::CONTROL,
            )),
            None,
        ))
        .unwrap();
    timeout(Duration::from_secs(5), fx.cancel_notified.notified())
        .await
        .expect("Ctrl+C dispatches SessionCommand::Cancel");
    assert!(fx.cancelling.load(Ordering::SeqCst) >= 1);

    let _ = req.respond_to.send(Err("cancelled".into()));

    wait_until(
        || {
            fx.has_notice(
                "model route change failed: cancelled. Use /model to check available routes.",
            )
        },
        "cancelled route notice",
    )
    .await;
    assert!(
        fx.queued_prompts.lock().unwrap().is_empty(),
        "blocked route input must not be replayed after a failed confirmation"
    );
    assert_eq!(
        fx.model_footers
            .lock()
            .unwrap()
            .last()
            .map(|(m, _)| m.as_str()),
        Some("gpt-5"),
        "cancelled switch must leave active model unchanged"
    );

    fx.shutdown().await;
}

#[tokio::test]
async fn ctrl_c_during_route_health_check_prevents_replay_even_if_reply_is_ready() {
    for simultaneous in [false, true] {
        let (checks, mut requests) = mpsc::channel(1);
        let fx = ModelSwitchLoopFixture::spawn_with_health_checks(Some(checks)).await;
        fx.input_tx
            .send(InputEvent::Line("/model small-model".into()))
            .unwrap();
        let request = fx.next_switch().await;
        // Admitting more than a channel's worth proves the UI has buffered
        // input before the switch fails, without timing sleeps.
        timeout(Duration::from_secs(5), async {
            for index in 0..=crate::ui::SESSION_INPUT_CHANNEL_CAPACITY {
                fx.input_tx
                    .send_async(InputEvent::Line(format!("held {index}")))
                    .await
                    .unwrap();
            }
        })
        .await
        .expect("input admitted during switch");
        request
            .respond_to
            .send(Err("model switch failed".into()))
            .unwrap();
        let mut health = timeout(Duration::from_secs(5), requests.recv())
            .await
            .expect("health request")
            .unwrap();
        fx.term_tx
            .send(TerminalEventCapture::default().capture(
                crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL,
                )),
                None,
            ))
            .unwrap();
        // On the current-thread runtime both become ready before the UI polls again.
        if simultaneous {
            health.send(false).unwrap();
        } else {
            timeout(Duration::from_secs(5), fx.cancel_notified.notified())
                .await
                .expect("Ctrl+C must reach the actor while the health reply is withheld");
            timeout(Duration::from_secs(5), health.closed())
                .await
                .expect("cancellation must release the pending health query");
        }
        wait_until(
            || fx.has_notice("model route change failed: model switch failed. Use /model to check available routes."),
            "failed switch settled after cancellation",
        )
        .await;
        let prompts = Arc::clone(&fx.queued_prompts);
        fx.shutdown().await;
        assert!(
            prompts.lock().unwrap().is_empty(),
            "cancelled prompts must never replay"
        );
        assert!(requests.try_recv().is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_clears_route_fifo_before_a_late_changed_receipt() {
    let fx = ModelSwitchLoopFixture::spawn().await;

    fx.input_tx
        .send(InputEvent::Line("/model small-model".into()))
        .unwrap();
    let req = fx.next_switch().await;
    fx.input_tx
        .send(InputEvent::Line("must not replay after ctrl-c".into()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(fx.queued_prompts.lock().unwrap().is_empty());

    fx.term_tx
        .send(TerminalEventCapture::default().capture(
            crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('c'),
                crossterm::event::KeyModifiers::CONTROL,
            )),
            None,
        ))
        .unwrap();
    timeout(Duration::from_secs(5), fx.cancel_notified.notified())
        .await
        .expect("Ctrl+C must cancel the in-flight route");

    fx.update_live_route("small-model");
    let _ = req.respond_to.send(Ok(shell::RouteChange::Changed));
    wait_until(
        || {
            fx.model_footers
                .lock()
                .unwrap()
                .last()
                .is_some_and(|(id, _)| id == "small-model")
        },
        "late changed receipt updates the target footer",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        fx.queued_prompts.lock().unwrap().is_empty(),
        "Ctrl+C-cancelled route FIFO must not replay after Changed"
    );

    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_stays_reachable_when_route_fifo_is_full() {
    let fx = ModelSwitchLoopFixture::spawn().await;

    fx.input_tx
        .send(InputEvent::Line("/model small-model".into()))
        .unwrap();
    let req = fx.next_switch().await;

    for index in 0..ROUTE_INPUT_QUEUE_CAPACITY {
        fx.input_tx
            .send_async(InputEvent::Line(format!("held input {index}")))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(fx.queued_prompts.lock().unwrap().is_empty());

    fx.term_tx
        .send(TerminalEventCapture::default().capture(
            crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('c'),
                crossterm::event::KeyModifiers::CONTROL,
            )),
            None,
        ))
        .unwrap();
    timeout(Duration::from_secs(5), fx.cancel_notified.notified())
        .await
        .expect("Ctrl+C remains reachable with a full route FIFO");
    assert!(fx.cancelling.load(Ordering::SeqCst) >= 1);

    let _ = req.respond_to.send(Err("cancelled while full".into()));
    wait_until(
        || fx.has_notice("model route change failed: cancelled while full. Use /model to check available routes."),
        "full FIFO cancellation notice",
    )
    .await;
    assert!(fx.queued_prompts.lock().unwrap().is_empty());
    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_model_switches_preserve_order_and_merge_adjacent_duplicates() {
    let fx = ModelSwitchLoopFixture::spawn().await;

    fx.input_tx
        .send(InputEvent::Line("/model small-model".into()))
        .unwrap();
    let req = fx.next_switch().await;
    assert_eq!(fx.switch_count.load(Ordering::SeqCst), 1);

    fx.input_tx
        .send(InputEvent::Line("/model gpt-5-mini".into()))
        .unwrap();
    fx.input_tx
        .send(InputEvent::Line("/model gpt-5-mini".into()))
        .unwrap();

    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(fx.switch_count.load(Ordering::SeqCst), 1);

    fx.update_live_route("small-model");
    let _ = req.respond_to.send(Ok(shell::RouteChange::Changed));
    wait_until(
        || {
            fx.model_footers
                .lock()
                .unwrap()
                .last()
                .is_some_and(|(id, _)| id == "small-model")
        },
        "first queued switch completes cleanly",
    )
    .await;
    let next = fx.next_switch().await;
    assert_eq!(next.model_id, "gpt-5-mini");
    assert_eq!(fx.switch_count.load(Ordering::SeqCst), 2);
    fx.update_live_route("gpt-5-mini");
    let _ = next.respond_to.send(Ok(shell::RouteChange::Changed));
    wait_until(
        || {
            fx.model_footers
                .lock()
                .unwrap()
                .last()
                .is_some_and(|(id, _)| id == "gpt-5-mini")
        },
        "second queued switch completes cleanly",
    )
    .await;

    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_fifo_backpressures_without_dropping_a_complete_input_event() {
    let fx = ModelSwitchLoopFixture::spawn().await;

    fx.input_tx
        .send(InputEvent::Line("/model small-model".into()))
        .unwrap();
    let req = fx.next_switch().await;

    let queued_inputs = ROUTE_INPUT_QUEUE_CAPACITY + 1;
    // The producer can fill the input channel before the UI gets a turn.
    // Wait for admission of the extra event without requiring a route receipt.
    timeout(Duration::from_secs(2), async {
        for index in 0..queued_inputs {
            fx.input_tx
                .send_async(InputEvent::Line(format!("queued route input {index}")))
                .await
                .unwrap();
        }
    })
    .await
    .expect("the UI should buffer input while the switch is pending");

    // Once the route FIFO is full, the extra event stays in the bounded input
    // receiver until the route receipt opens space.
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        fx.queued_prompts.lock().unwrap().is_empty(),
        "route-buffered input must not be dispatched before confirmation"
    );

    fx.update_live_route("small-model");
    let _ = req.respond_to.send(Ok(shell::RouteChange::Changed));
    wait_until(
        || fx.queued_prompts.lock().unwrap().len() == queued_inputs,
        "all route-buffered inputs are delivered after confirmation",
    )
    .await;

    {
        let prompts = fx.queued_prompts.lock().unwrap();
        assert_eq!(prompts.len(), queued_inputs);
        for (index, (text, _)) in prompts.iter().enumerate() {
            assert_eq!(text, &format!("queued route input {index}"));
        }
    }

    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sustained_route_input_is_bounded_and_lossless_after_confirmation() {
    let fx = ModelSwitchLoopFixture::spawn().await;

    fx.input_tx
        .send(InputEvent::Line("/model small-model".into()))
        .unwrap();
    let req = fx.next_switch().await;
    let total = ROUTE_INPUT_QUEUE_CAPACITY * 4;
    let producer_tx = fx.input_tx.clone();
    let producer = tokio::spawn(async move {
        for index in 0..total {
            producer_tx
                .send_async(InputEvent::Line(format!("continuous input {index}")))
                .await
                .unwrap();
        }
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !producer.is_finished(),
        "bounded producer should apply backpressure"
    );
    assert!(fx.queued_prompts.lock().unwrap().is_empty());

    fx.update_live_route("small-model");
    let _ = req.respond_to.send(Ok(shell::RouteChange::Changed));
    timeout(Duration::from_secs(5), producer)
        .await
        .expect("producer should resume after route confirmation")
        .expect("producer task");
    wait_until(
        || fx.queued_prompts.lock().unwrap().len() == total,
        "all continuously produced inputs are delivered",
    )
    .await;

    {
        let prompts = fx.queued_prompts.lock().unwrap();
        assert_eq!(prompts.len(), total);
        for (index, (text, _)) in prompts.iter().enumerate() {
            assert_eq!(text, &format!("continuous input {index}"));
        }
    }
    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_window_switch_updates_only_after_confirmation() {
    let fx = ModelSwitchLoopFixture::spawn().await;
    let unknown_route = fx
        .routes
        .iter()
        .find(|r| r.model_id == "unknown-model")
        .expect("unknown-model route");
    assert!(
        !unknown_route.endpoint.context_window_overridden,
        "test fixture requires unknown-model to have context_window_overridden = false"
    );

    fx.input_tx
        .send(InputEvent::Line("/model unknown-model".into()))
        .unwrap();
    let req = fx.next_switch().await;
    assert_eq!(req.model_id, "unknown-model");

    tokio::time::sleep(Duration::from_millis(30)).await;

    fx.update_live_route("unknown-model");
    let _ = req.respond_to.send(Ok(shell::RouteChange::Changed));

    wait_until(
        || {
            !fx.has_notice(
                "Target context window unknown; fit check skipped (next-turn overflow recovery remains active)",
            ) && fx
                .model_footers
                .lock()
                .unwrap()
                .last()
                .is_some_and(|(id, _)| id == "unknown-model")
        },
        "unknown-window footer update",
    )
    .await;

    fx.shutdown().await;
}

#[test]
fn subagent_view_still_rejects_slash_model_command() {
    assert!(!crate::input::is_subagent_allowed_command(
        &SlashCommand::Model { id: None }
    ));
    assert!(!crate::input::is_subagent_allowed_command(
        &SlashCommand::Model {
            id: Some("small-model".into())
        }
    ));
    assert!(!crate::input::is_subagent_allowed_command(
        &SlashCommand::SmallModel {
            id: Some("small-model".into())
        }
    ));
    assert!(!crate::input::is_subagent_allowed_command(
        &SlashCommand::SmallModel { id: None }
    ));

    let mut v = TuiView::headless_for_test(100, 24);
    v.open_live_subagent("child-agent".into());
    assert!(!v.subagent_view_stack.is_empty());

    for cmd in ["/model", "/model small-model"] {
        v.toast = None;
        v.input.set_text(cmd);
        assert_eq!(
            v.handle_crossterm(enter_key()),
            None,
            "{cmd} must be rejected while viewing subagent transcript"
        );
        assert!(
            v.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Only available in root session")),
            "expected root-only toast for {cmd}: {:?}",
            v.toast.as_ref().map(|t| t.text.as_str())
        );
        assert!(v.overlays.model.is_none());
        assert_eq!(v.input.buffer(), cmd);
        v.input.clear();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn error_notices_preserve_model_and_surface_exact_compacted_and_unconfirmed_text() {
    let fx = ModelSwitchLoopFixture::spawn().await;

    fx.input_tx
        .send(InputEvent::Line("/model small-model".into()))
        .unwrap();
    let req = fx.next_switch().await;
    let _ = req.respond_to.send(Err("post-compact overflow".into()));
    wait_until(
        || fx.has_notice("model route change failed: post-compact overflow. Use /model to check available routes."),
        "route change error notice",
    )
    .await;
    assert_eq!(
        fx.model_footers
            .lock()
            .unwrap()
            .last()
            .map(|(m, _)| m.as_str()),
        Some("gpt-5")
    );

    fx.input_tx
        .send(InputEvent::Line("/model gpt-5-mini".into()))
        .unwrap();
    let req = fx.next_switch().await;
    let _ = req.respond_to.send(Err("route save unconfirmed".into()));
    wait_until(
        || fx.has_notice("model route change failed: route save unconfirmed. Use /model to check available routes."),
        "route change error notice",
    )
    .await;
    assert_eq!(
        fx.model_footers
            .lock()
            .unwrap()
            .last()
            .map(|(m, _)| m.as_str()),
        Some("gpt-5")
    );

    fx.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn images_omitted_noted_resets_on_confirmed_switch_and_model_windows() {
    // 1. Direct SessionRuntime check: failure keeps images_omitted_noted=true, confirmation resets to false.
    {
        use clap::Parser;

        let dir = tempfile::tempdir().expect("tempdir");
        let toml = r#"
provider = "openai"
model = "gpt-5"

[[providers]]
id = "openai"
api = "chat_completions"
base_url = "https://api.example.com/v1"
api_key = "test-key"

[[providers.models]]
id = "gpt-5"
context_window = 128000
max_completion_tokens = 4096

[[providers.models]]
id = "small-model"
context_window = 8192
max_completion_tokens = 1024
"#;
        let cfg = crate::config::load_config(
            &crate::Cli::try_parse_from(["tandrio"]).expect("cli"),
            &crate::EnvSnapshot::default(),
            Some(toml),
        )
        .expect("load_config");
        let (startup, routes) = crate::route_snapshots(&cfg);
        let live_slot = Arc::new(Mutex::new(startup.clone()));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (_event_tx, event_rx) = shell::session_event_channel();
        let handle = shell::SessionHandle::from_parts(
            cmd_tx,
            event_rx,
            "images-omitted-rt-test".into(),
            dir.path().to_path_buf(),
            dir.path().join("session.jsonl"),
            Arc::new(AtomicPermission::allow_all()),
        );
        let actor = tokio::spawn(async move {
            let mut fail_next = true;
            while let Some(cmd) = cmd_rx.recv().await {
                if let SessionCommand::SetRoute { respond_to, .. } = cmd {
                    if fail_next {
                        fail_next = false;
                        let _ = respond_to.send(Err("rejected".into()));
                    } else {
                        let _ = respond_to.send(Ok(shell::RouteChange::Changed));
                    }
                }
            }
        });

        let mut rt = runtime_with_handle(handle);
        rt.catalog = cfg.catalog;
        rt.route_memory
            .set_routes(routes, protocol::ThinkingLevel::Medium);
        *rt.route_memory.live.lock().unwrap() = startup;
        let _ = live_slot;
        rt.images_omitted_noted = true;

        let mut view = RecordingView::new();
        rt.dispatch_input(InputEvent::Line("/model small-model".into()), &mut view)
            .await;
        rt.finish_route_receipt_for_test(&mut view).await;
        assert!(
            rt.images_omitted_noted,
            "failed switch must not reset images_omitted_noted"
        );

        rt.dispatch_input(InputEvent::Line("/model small-model".into()), &mut view)
            .await;
        rt.finish_route_receipt_for_test(&mut view).await;
        assert!(
            !rt.images_omitted_noted,
            "confirmed switch Ok(success) must reset images_omitted_noted"
        );
        drop(rt);
        let _ = actor.await;
    }

    // 2. Live event_loop check: pending ModelWindows and an Unchanged receipt
    //    preserve images_omitted_noted, while Changed resets it.
    let fx = ModelSwitchLoopFixture::spawn().await;
    let _ = fx.event_tx.send(SessionEvent::ImagesOmitted);
    wait_until(
        || fx.notice_count("images omitted for this model") == 1,
        "initial images omitted notice",
    )
    .await;

    // Duplicate ImagesOmitted on the same model is suppressed while images_omitted_noted == true.
    let _ = fx.event_tx.send(SessionEvent::ImagesOmitted);
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(fx.notice_count("images omitted for this model"), 1);

    fx.input_tx
        .send(InputEvent::Line("/model small-model".into()))
        .unwrap();
    let req = fx.next_switch().await;

    // Emit ModelWindows + ImagesOmitted as SessionActor does during commit before switch_res arrives.
    let _ = fx.event_tx.send(SessionEvent::ModelWindows {
        context_window: 8192,
        context_window_known: true,
        max_completion_tokens: 1024,
    });
    let _ = fx.event_tx.send(SessionEvent::ImagesOmitted);
    wait_until(
        || fx.notice_count("images omitted for this model") == 1,
        "pending ModelWindows keeps images omitted sticky",
    )
    .await;

    fx.update_live_route("small-model");
    let _ = req.respond_to.send(Ok(shell::RouteChange::Changed));
    wait_until(
        || {
            fx.model_footers
                .lock()
                .unwrap()
                .last()
                .is_some_and(|(id, _)| id == "small-model")
        },
        "footer switched to small-model",
    )
    .await;

    let _ = fx.event_tx.send(SessionEvent::ImagesOmitted);
    wait_until(
        || fx.notice_count("images omitted for this model") == 2,
        "confirmed Ok(success) reset images_omitted_noted for next turn",
    )
    .await;

    fx.shutdown().await;
}

#[tokio::test]
async fn unchanged_route_receipt_keeps_image_sticky_and_emits_no_model_notice() {
    use clap::Parser;

    let dir = tempfile::tempdir().expect("tempdir");
    let toml = r#"
provider = "openai"
model = "gpt-5"

[[providers]]
id = "openai"
api = "chat_completions"
base_url = "https://api.example.com/v1"
api_key = "test-key"

[[providers.models]]
id = "gpt-5"
context_window = 128000
max_completion_tokens = 4096

[[providers.models]]
id = "small-model"
context_window = 8192
max_completion_tokens = 1024
"#;
    let cfg = crate::config::load_config(
        &crate::Cli::try_parse_from(["tandrio"]).expect("cli"),
        &crate::EnvSnapshot::default(),
        Some(toml),
    )
    .expect("load_config");
    let (startup, routes) = crate::route_snapshots(&cfg);
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = shell::session_event_channel();
    let handle = shell::SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "unchanged-route-test".into(),
        dir.path().to_path_buf(),
        dir.path().join("session.jsonl"),
        Arc::new(AtomicPermission::allow_all()),
    );
    let actor = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            if let SessionCommand::SetRoute { respond_to, .. } = cmd {
                let _ = respond_to.send(Ok(shell::RouteChange::Unchanged));
            }
        }
    });

    let mut rt = runtime_with_handle(handle);
    rt.catalog = cfg.catalog;
    rt.route_memory
        .set_routes(routes, protocol::ThinkingLevel::Medium);
    *rt.route_memory.live.lock().unwrap() = startup;
    rt.images_omitted_noted = true;
    let mut view = RecordingView::new();

    rt.dispatch_input(InputEvent::Line("/model small-model".into()), &mut view)
        .await;
    rt.finish_route_receipt_for_test(&mut view).await;

    assert!(
        rt.images_omitted_noted,
        "Unchanged must keep the image notice sticky"
    );
    assert!(
        !view
            .systems
            .lock()
            .unwrap()
            .iter()
            .any(|line| line == "model: small-model"),
        "Unchanged must not emit model feedback"
    );

    drop(rt);
    let _ = actor.await;
}
