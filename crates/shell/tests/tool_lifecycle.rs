use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chat::ChatStateHandle;
use sampler::scripted_handle;
use shell::session::tool_calls::{execute_tool_calls, ToolBatch};

async fn run_tool_calls(
    calls: Vec<protocol::ToolCall>,
    ctx: &shell::TurnCtx,
    cancel: &tokio_util::sync::CancellationToken,
) -> ToolBatch {
    let tools = ctx.bridge.snapshot();
    execute_tool_calls(calls, ctx, cancel, &tools).await
}

use protocol::{
    ApiBackend, ConversationItem, InvocationOutcome, InvocationPhase, ProviderScope, ToolCall,
};
use schemars::JsonSchema;
use serde::Deserialize;
use shell::{session_event_channel, SessionEvent, SessionEventReceiver, TurnCtx, TurnOutcome};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{
    AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle, PermissionPolicy,
    PermissionRule, RuleAction, RuleTool, SessionPolicy, Tool, ToolBridge, ToolContext,
    ToolOutputDelta, ToolRunResult,
};
use chat::rewind::CheckpointTaint;

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

fn empty_policy() -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(&[]).unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

fn deny_read_policy() -> SessionPolicy {
    let policy = PermissionPolicy::compile(&[PermissionRule {
        action: RuleAction::Deny,
        tool: RuleTool::Read,
        pattern: Some("**/*".into()),
    }])
    .unwrap();
    SessionPolicy {
        policy,
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FixtureArgs {}

#[derive(Clone)]
struct FixtureTool {
    id: &'static str,
    calls: Arc<AtomicUsize>,
    started: Arc<Notify>,
    returned: Arc<AtomicBool>,
    gate: Option<Arc<Notify>>,
    panic: bool,
    deltas: Vec<String>,
    result: ToolRunResult,
}

impl FixtureTool {
    fn succeeding(id: &'static str, prompt_text: &str) -> Self {
        Self {
            id,
            calls: Arc::new(AtomicUsize::new(0)),
            started: Arc::new(Notify::new()),
            returned: Arc::new(AtomicBool::new(false)),
            gate: None,
            panic: false,
            deltas: Vec::new(),
            result: ToolRunResult::from_outcome(
                InvocationOutcome::Succeeded,
                prompt_text,
                prompt_text,
            ),
        }
    }

    fn gated(id: &'static str, prompt_text: &str, gate: Arc<Notify>) -> Self {
        let mut tool = Self::succeeding(id, prompt_text);
        tool.gate = Some(gate);
        tool
    }

    fn panicking(id: &'static str) -> Self {
        let mut tool = Self::succeeding(id, "unused");
        tool.panic = true;
        tool
    }

    fn with_outcome(id: &'static str, outcome: InvocationOutcome, prompt_text: &str) -> Self {
        let mut tool = Self::succeeding(id, prompt_text);
        tool.result = ToolRunResult::from_outcome(outcome, prompt_text, prompt_text);
        tool
    }
}

#[async_trait]
impl Tool for FixtureTool {
    type Args = FixtureArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        self.id
    }

    fn description(&self) -> &'static str {
        "lifecycle fixture"
    }

    async fn run(&self, ctx: &ToolContext, _args: Self::Args) -> Self::Output {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        if self.panic {
            panic!("fixture boom");
        }
        if let Some(gate) = &self.gate {
            tokio::select! {
                _ = ctx.cancel.cancelled() => {
                    self.returned.store(true, Ordering::SeqCst);
                    return ToolRunResult::from_outcome(
                        InvocationOutcome::Cancelled,
                        "quiet halt",
                        "quiet",
                    );
                }
                _ = gate.notified() => {}
            }
        }
        if let Some(tx) = &ctx.output {
            for text in &self.deltas {
                let _ = tx.send(ToolOutputDelta { text: text.clone() }).await;
            }
        }
        self.returned.store(true, Ordering::SeqCst);
        self.result.clone()
    }
}

struct ScriptedPermission {
    bypass: AtomicBool,
    accept_edits: AtomicBool,
    grants: Mutex<Vec<PermissionGrant>>,
    decisions: Mutex<VecDeque<PermissionDecision>>,
    seen: Mutex<Vec<String>>,
    request_started: Arc<Notify>,
    request_release: Option<Arc<Notify>>,
}

impl ScriptedPermission {
    fn new(decisions: impl IntoIterator<Item = PermissionDecision>) -> Self {
        Self {
            bypass: AtomicBool::new(false),
            accept_edits: AtomicBool::new(false),
            grants: Mutex::new(Vec::new()),
            decisions: Mutex::new(decisions.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
            request_started: Arc::new(Notify::new()),
            request_release: None,
        }
    }

    fn hanging(release: Arc<Notify>) -> Self {
        let mut permission = Self::new([PermissionDecision::Allow, PermissionDecision::Allow]);
        permission.request_release = Some(release);
        permission
    }
}

#[async_trait]
impl PermissionHandle for ScriptedPermission {
    async fn request(
        &self,
        name: &str,
        _summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.seen.lock().expect("seen").push(name.to_string());
        self.request_started.notify_one();
        if let Some(release) = &self.request_release {
            release.notified().await;
        }
        self.decisions
            .lock()
            .expect("decisions")
            .pop_front()
            .unwrap_or(PermissionDecision::Deny)
    }

    fn set_bypass(&self, on: bool) {
        self.bypass.store(on, Ordering::SeqCst);
    }

    fn bypass(&self) -> bool {
        self.bypass.load(Ordering::SeqCst)
    }

    fn set_accept_edits(&self, on: bool) {
        self.accept_edits.store(on, Ordering::SeqCst);
    }

    fn accept_edits(&self) -> bool {
        self.accept_edits.load(Ordering::SeqCst)
    }

    fn grant(&self, grant: PermissionGrant) {
        self.grants.lock().expect("grants").push(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants
            .lock()
            .expect("grants")
            .iter()
            .any(|stored| stored == grant)
    }
}

async fn turn_ctx(
    cwd: PathBuf,
    permission: Arc<dyn PermissionHandle>,
    policy: SessionPolicy,
    bridge: Arc<ToolBridge>,
) -> (TurnCtx, ChatStateHandle, SessionEventReceiver) {
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let (events, rx) = session_event_channel();
    let (sink, mut task_rx) = tools::TaskEventSink::channel();
    bridge.tasks.set_event_sink(sink);
    let events_clone = events.clone();
    let session_id = "test-session".to_string();
    tokio::spawn(async move {
        while let Some(event) = task_rx.recv().await {
            match event {
                tools::TaskLifecycleEvent::Started(start) => {
                    let _ = events_clone.send(SessionEvent::TaskStarted {
                        session_id: start.owner_session_id.unwrap_or_else(|| session_id.clone()),
                        task_id: start.id,
                        tool_call_id: start.tool_call_id,
                        command: start.command,
                        description: start.description,
                        cwd: start.cwd,
                        started_at_ms: start.started_at_ms,
                        correlation: None,
                    });
                }
                tools::TaskLifecycleEvent::Completed(complete) => {
                    let label = complete
                        .snapshot
                        .description
                        .clone()
                        .unwrap_or_else(|| complete.snapshot.command.clone());
                    let termination = complete
                        .snapshot
                        .termination
                        .unwrap_or(tools::TerminationReason::Unknown);
                    let duration_ms = complete
                        .snapshot
                        .finished_at_ms
                        .unwrap_or(complete.snapshot.started_at_ms)
                        .saturating_sub(complete.snapshot.started_at_ms);
                    let summary = format!("{}: {:?}", label, termination);
                    let _ = events_clone.send(SessionEvent::TaskCompleted {
                        session_id: complete
                            .snapshot
                            .owner_session_id
                            .unwrap_or_else(|| session_id.clone()),
                        task_id: complete.id,
                        tool_call_id: complete.snapshot.tool_call_id,
                        label,
                        duration_ms,
                        termination,
                        output_drain_incomplete: complete.snapshot.output_drain_incomplete,
                        cleanup_unconfirmed: complete.snapshot.cleanup_unconfirmed,
                        log_availability: complete.snapshot.log_availability,
                        summary,
                        correlation: None,
                    });
                }
                tools::TaskLifecycleEvent::ForegroundSpawned { call_id } => {
                    let _ = events_clone.send(SessionEvent::ForegroundBashSpawned { call_id });
                }
                tools::TaskLifecycleEvent::ForegroundCleared { call_id } => {
                    let _ = events_clone.send(SessionEvent::ForegroundBashCleared { call_id });
                }
            }
        }
    });
    *bridge.shell_state().lock().expect("shell cwd") = tools::ShellState::new(cwd.clone());
    let ctx = TurnCtx {
        sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
        sampler,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat: chat.clone(),
        bridge,
        permission,
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "grok-4"),
        policy,
        events,
        max_turns: None,
        rewind: Arc::new(shell::RewindState::new(cwd.join("session.jsonl"))),
        compact: shell::CompactPolicy::new(),
        cwd,
        extensions: shell::ExtensionOps::disabled(),
        cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
        inject_pause: shell::TurnCtx::idle_inject_pause(),
        accepts_images: true,
        routes: Vec::new(),
        default_thinking_level: protocol::ThinkingLevel::Medium,
        route_name: String::new(),
        reasoning: false,
        thinking_level: TurnCtx::idle_thinking_level(),
        thinking_map: std::collections::BTreeMap::new(),
        sampling_blocked: false,
        startup_route: None,
        live_route: None,
        rewind_test_hold: TurnCtx::idle_rewind_hold(),
        steer_note: shell::INTERJECTION_NOTE,
        resume_queue_after_cancel: false,
        changes: None,
        executor_session_id: String::new(),
        change_turn: shell::TurnCtx::idle_change_turn(),
        background_task_auto_wake: true,
        tasks_coordinator: shell::TurnCtx::idle_tasks_coordinator(),
        inbox_drainer: None,
        current_turn_id: shell::TurnCtx::idle_current_turn_id(),
        live_root_policy: None,
        caller_taint: None,
        event_correlation: None,
    };
    (ctx, chat, rx)
}

fn mvp_with(tools: impl IntoIterator<Item = FixtureTool>) -> Arc<ToolBridge> {
    let mut bridge = ToolBridge::new();
    for tool in tools {
        bridge.register(tool);
    }
    Arc::new(bridge)
}

async fn recv_until(
    rx: &mut SessionEventReceiver,
    events: &mut Vec<SessionEvent>,
    pred: impl Fn(&SessionEvent) -> bool,
) {
    loop {
        let event = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for session event")
            .expect("event channel closed");
        let matched = pred(&event);
        events.push(event);
        if matched {
            return;
        }
    }
}

fn drain_ready(rx: &mut SessionEventReceiver, events: &mut Vec<SessionEvent>) {
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
}

fn finished_ids(events: &[SessionEvent]) -> Vec<(&str, InvocationOutcome)> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ToolFinished {
                call_id, outcome, ..
            } => Some((call_id.as_str(), *outcome)),
            _ => None,
        })
        .collect()
}

fn prepared_ids(events: &[SessionEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ToolCallPrepared { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect()
}

fn count_finished(events: &[SessionEvent], call_id: &str) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                event,
                SessionEvent::ToolFinished { call_id: id, .. } if id == call_id
            )
        })
        .count()
}

async fn persisted_results(
    chat: &ChatStateHandle,
) -> Vec<(String, bool, Option<InvocationOutcome>, String)> {
    chat.items()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some((
                result.tool_call_id,
                result.ok.unwrap_or(false),
                result.outcome,
                result.content,
            )),
            _ => None,
        })
        .collect()
}

fn assert_one_terminal_each(events: &[SessionEvent], ids: &[&str]) {
    for id in ids {
        assert_eq!(
            count_finished(events, id),
            1,
            "call {id} must have exactly one ToolFinished: {events:?}"
        );
    }
    let finished = finished_ids(events);
    assert_eq!(
        finished.len(),
        ids.len(),
        "no extra ToolFinished events: {finished:?}"
    );
}

fn contains_error_keyword(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["error", "fail", "timeout", "cancel", "denied", "skip"]
        .iter()
        .any(|needle| lower.contains(needle))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_a_fast_b_finishes_without_waiting_for_a() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Arc::new(Notify::new());
    let slow = FixtureTool::gated("read_file", "slow-body", gate.clone());
    let fast = FixtureTool::succeeding("list_dir", "fast-body");
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::deny_by_default()),
        empty_policy(),
        mvp_with([slow.clone(), fast.clone()]),
    )
    .await;
    let cancel = CancellationToken::new();
    let calls = vec![
        tool_call("a", "read_file", r#"{"target_file":"slow"}"#),
        tool_call("b", "list_dir", r#"{"target_directory":"."}"#),
    ];
    let exec = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel).await });
    let mut events = Vec::new();
    recv_until(&mut rx, &mut events, |event| {
        matches!(
            event,
            SessionEvent::ToolFinished { call_id, .. } if call_id == "b"
        )
    })
    .await;
    assert!(
        !events.iter().any(|event| matches!(
            event,
            SessionEvent::ToolFinished { call_id, .. } if call_id == "a"
        )),
        "B must finish while A is still running: {events:?}"
    );
    gate.notify_waiters();
    let batch = timeout(Duration::from_secs(2), exec)
        .await
        .expect("batch")
        .expect("join");
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
    recv_until(&mut rx, &mut events, |event| {
        matches!(
            event,
            SessionEvent::ToolFinished { call_id, .. } if call_id == "a"
        )
    })
    .await;
    assert_eq!(prepared_ids(&events), ["a", "b"]);
    assert_one_terminal_each(&events, &["a", "b"]);
    let results = persisted_results(&chat).await;
    assert_eq!(
        results
            .iter()
            .map(|(id, _, outcome, content)| (id.as_str(), *outcome, content.as_str()))
            .collect::<Vec<_>>(),
        [
            ("a", Some(InvocationOutcome::Succeeded), "slow-body"),
            ("b", Some(InvocationOutcome::Succeeded), "fast-body"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fast_b_finishes_while_later_permission_still_pending() {
    let dir = tempfile::tempdir().unwrap();
    let slow_gate = Arc::new(Notify::new());
    let perm_release = Arc::new(Notify::new());
    let slow = FixtureTool::gated("read_file", "slow-body", slow_gate.clone());
    let fast = FixtureTool::succeeding("list_dir", "fast-body");
    let write = FixtureTool::succeeding("write_file", "wrote");
    let permission = Arc::new(ScriptedPermission::hanging(perm_release.clone()));
    let perm_started = permission.request_started.notified();
    tokio::pin!(perm_started);
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        permission.clone(),
        empty_policy(),
        mvp_with([slow.clone(), fast.clone(), write.clone()]),
    )
    .await;
    let cancel = CancellationToken::new();
    let calls = vec![
        tool_call("a", "read_file", r#"{"target_file":"slow"}"#),
        tool_call("b", "list_dir", r#"{"target_directory":"."}"#),
        tool_call("c", "write_file", r#"{"path":"out.txt","content":"x"}"#),
    ];
    let exec = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel).await });
    let mut events = Vec::new();
    recv_until(&mut rx, &mut events, |event| {
        matches!(
            event,
            SessionEvent::ToolFinished { call_id, .. } if call_id == "b"
        )
    })
    .await;
    timeout(Duration::from_secs(2), perm_started)
        .await
        .expect("C permission should be pending");
    assert!(
        !events.iter().any(|event| matches!(
            event,
            SessionEvent::ToolFinished { call_id, .. } if call_id == "c"
        )),
        "C must still be pending permission: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::ToolPhaseChanged {
                call_id,
                phase: InvocationPhase::AwaitingPermission,
            } if call_id == "c"
        )),
        "C should be awaiting permission: {events:?}"
    );
    perm_release.notify_waiters();
    slow_gate.notify_waiters();
    let batch = timeout(Duration::from_secs(2), exec)
        .await
        .expect("batch")
        .expect("join");
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
    drain_ready(&mut rx, &mut events);
    if count_finished(&events, "c") == 0 {
        recv_until(&mut rx, &mut events, |event| {
            matches!(
                event,
                SessionEvent::ToolFinished { call_id, .. } if call_id == "c"
            )
        })
        .await;
    }
    assert_eq!(prepared_ids(&events)[..3], ["a", "b", "c"]);
    assert_one_terminal_each(&events, &["a", "b", "c"]);
    let results = persisted_results(&chat).await;
    assert_eq!(
        results
            .iter()
            .map(|(id, _, outcome, _)| (id.as_str(), *outcome))
            .collect::<Vec<_>>(),
        [
            ("a", Some(InvocationOutcome::Succeeded)),
            ("b", Some(InvocationOutcome::Succeeded)),
            ("c", Some(InvocationOutcome::Succeeded)),
        ]
    );
    assert_eq!(write.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_and_natural_finish_do_not_duplicate_events() {
    let dir = tempfile::tempdir().unwrap();
    let fast = FixtureTool::succeeding("read_file", "done");
    let gated = FixtureTool::gated("list_dir", "later", Arc::new(Notify::new()));
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::deny_by_default()),
        empty_policy(),
        mvp_with([fast.clone(), gated.clone()]),
    )
    .await;
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let calls = vec![
        tool_call("a", "read_file", r#"{"target_file":"fast"}"#),
        tool_call("b", "list_dir", r#"{"target_directory":"."}"#),
    ];
    let exec = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel_task).await });
    let mut events = Vec::new();
    recv_until(&mut rx, &mut events, |event| {
        matches!(
            event,
            SessionEvent::ToolFinished { call_id, .. } if call_id == "a"
        )
    })
    .await;
    cancel.cancel();
    let batch = timeout(Duration::from_secs(2), exec)
        .await
        .expect("batch")
        .expect("join");
    assert!(
        matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)),
        "{batch:?}"
    );
    let _ = timeout(Duration::from_millis(200), async {
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
    })
    .await;
    assert_eq!(count_finished(&events, "a"), 1, "{events:?}");
    assert_eq!(count_finished(&events, "b"), 1, "{events:?}");
    let results = persisted_results(&chat).await;
    assert_eq!(
        results
            .iter()
            .map(|(id, _, _, _)| id.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
}

#[tokio::test]
async fn policy_deny_is_denied_without_executing() {
    let dir = tempfile::tempdir().unwrap();
    let read = FixtureTool::succeeding("read_file", "secret");
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::deny_by_default()),
        deny_read_policy(),
        mvp_with([read.clone()]),
    )
    .await;
    let batch = run_tool_calls(
        vec![tool_call(
            "a",
            "read_file",
            r#"{"target_file":"secret.txt"}"#,
        )],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
    let mut events = Vec::new();
    recv_until(&mut rx, &mut events, |event| {
        matches!(event, SessionEvent::ToolFinished { .. })
    })
    .await;
    assert_eq!(prepared_ids(&events), ["a"]);
    assert_eq!(finished_ids(&events), [("a", InvocationOutcome::Denied)]);
    assert!(!events
        .iter()
        .any(|event| matches!(event, SessionEvent::ToolStarted { .. })));
    assert_eq!(read.calls.load(Ordering::SeqCst), 0);
    let results = persisted_results(&chat).await;
    assert_eq!(results[0].0, "a");
    assert_eq!(results[0].2, Some(InvocationOutcome::Denied));
    assert!(!results[0].1);
}

#[tokio::test]
async fn illegal_arguments_are_failed_without_executing() {
    let dir = tempfile::tempdir().unwrap();
    let read = FixtureTool::succeeding("read_file", "secret");
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::deny_by_default()),
        empty_policy(),
        mvp_with([read.clone()]),
    )
    .await;
    let batch = run_tool_calls(
        vec![tool_call("a", "read_file", "not-json")],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
    let mut events = Vec::new();
    recv_until(&mut rx, &mut events, |event| {
        matches!(event, SessionEvent::ToolFinished { .. })
    })
    .await;
    match &events[0] {
        SessionEvent::ToolCallPrepared {
            call_id,
            name,
            display,
            ..
        } => {
            assert_eq!(call_id, "a");
            assert_eq!(name, "read_file");
            assert!(display.is_none(), "invalid JSON must use a safe summary");
        }
        other => panic!("expected Prepared, got {other:?}"),
    }
    assert_eq!(finished_ids(&events), [("a", InvocationOutcome::Failed)]);
    assert_eq!(read.calls.load(Ordering::SeqCst), 0);
    let results = persisted_results(&chat).await;
    assert_eq!(results[0].2, Some(InvocationOutcome::Failed));
    assert!(results[0].3.contains("invalid tool arguments"));
}

#[tokio::test]
async fn unknown_tool_uses_generic_display() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    let _ = run_tool_calls(
        vec![tool_call("a", "mystery_tool", r#"{"x":1}"#)],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    let mut events = Vec::new();
    recv_until(&mut rx, &mut events, |event| {
        matches!(event, SessionEvent::ToolFinished { .. })
    })
    .await;
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolCallPrepared {
            name,
            display: None,
            ..
        } if name == "mystery_tool"
    )));
    assert_eq!(finished_ids(&events), [("a", InvocationOutcome::Failed)]);
    let results = persisted_results(&chat).await;
    assert_eq!(results[0].2, Some(InvocationOutcome::Failed));
}

#[tokio::test]
async fn user_deny_skips_remaining_calls() {
    let dir = tempfile::tempdir().unwrap();
    let first = FixtureTool::succeeding("write_file", "wrote");
    let second = FixtureTool::succeeding("bash", "ran");
    let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Deny]));
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        permission.clone(),
        empty_policy(),
        mvp_with([first.clone(), second.clone()]),
    )
    .await;
    let batch = run_tool_calls(
        vec![
            tool_call("a", "write_file", r#"{"path":"a.txt","content":"x"}"#),
            tool_call("b", "bash", r#"{"command":"true"}"#),
        ],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)),
        "{batch:?}"
    );
    let mut events = Vec::new();
    drain_ready(&mut rx, &mut events);
    assert_eq!(prepared_ids(&events), ["a", "b"]);
    assert_eq!(
        finished_ids(&events),
        [
            ("a", InvocationOutcome::Denied),
            ("b", InvocationOutcome::Skipped),
        ]
    );
    assert_eq!(first.calls.load(Ordering::SeqCst), 0);
    assert_eq!(second.calls.load(Ordering::SeqCst), 0);
    assert_eq!(permission.seen.lock().unwrap().len(), 1);
    let results = persisted_results(&chat).await;
    assert_eq!(
        results
            .iter()
            .map(|(id, _, outcome, _)| (id.as_str(), *outcome))
            .collect::<Vec<_>>(),
        [
            ("a", Some(InvocationOutcome::Denied)),
            ("b", Some(InvocationOutcome::Skipped)),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_while_waiting_for_lock_is_cancelled_without_executing() {
    let dir = tempfile::tempdir().unwrap();
    let holder_gate = Arc::new(Notify::new());
    let perm_release = Arc::new(Notify::new());
    let holder = FixtureTool::gated("bash", "held", holder_gate.clone());
    let waiter = FixtureTool::succeeding("write_file", "wrote");
    let permission = Arc::new(ScriptedPermission::hanging(perm_release.clone()));
    let first_perm = permission.request_started.notified();
    tokio::pin!(first_perm);
    let holder_started = holder.started.notified();
    tokio::pin!(holder_started);
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        permission.clone(),
        empty_policy(),
        mvp_with([holder.clone(), waiter.clone()]),
    )
    .await;
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let calls = vec![
        tool_call("a", "bash", r#"{"command":"true"}"#),
        tool_call("b", "write_file", r#"{"path":"out.txt","content":"x"}"#),
    ];
    let exec = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel_task).await });
    timeout(Duration::from_secs(2), first_perm)
        .await
        .expect("bash permission");
    perm_release.notify_one();
    timeout(Duration::from_secs(2), holder_started)
        .await
        .expect("exclusive holder should start");
    perm_release.notify_one();
    recv_until(&mut rx, &mut Vec::new(), |event| {
        matches!(
            event,
            SessionEvent::ToolPhaseChanged {
                call_id,
                phase: InvocationPhase::WaitingForExecution,
            } if call_id == "b"
        )
    })
    .await;
    cancel.cancel();
    let batch = timeout(Duration::from_secs(2), exec)
        .await
        .expect("batch")
        .expect("join");
    assert!(
        matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)),
        "{batch:?}"
    );
    holder_gate.notify_waiters();
    let mut events = Vec::new();
    let _ = timeout(Duration::from_millis(300), async {
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
    })
    .await;
    assert_eq!(count_finished(&events, "b"), 1, "{events:?}");
    assert!(
        finished_ids(&events)
            .iter()
            .any(|(id, outcome)| *id == "b" && *outcome == InvocationOutcome::Cancelled),
        "{events:?}"
    );
    assert_eq!(waiter.calls.load(Ordering::SeqCst), 0);
    let results = persisted_results(&chat).await;
    assert_eq!(results[1].0, "b");
    assert_eq!(results[1].2, Some(InvocationOutcome::Cancelled));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_in_flight_non_mutating_is_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let gated = FixtureTool::gated("read_file", "body", Arc::new(Notify::new()));
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::deny_by_default()),
        empty_policy(),
        mvp_with([gated.clone()]),
    )
    .await;
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let calls = vec![tool_call("a", "read_file", r#"{"target_file":"x"}"#)];
    let exec = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel_task).await });
    timeout(Duration::from_secs(2), gated.started.notified())
        .await
        .expect("in-flight tool should start");
    cancel.cancel();
    let batch = timeout(Duration::from_secs(2), exec)
        .await
        .expect("batch")
        .expect("join");
    assert!(
        matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)),
        "{batch:?}"
    );
    let mut events = Vec::new();
    recv_until(&mut rx, &mut events, |event| {
        matches!(event, SessionEvent::ToolFinished { .. })
    })
    .await;
    assert_eq!(finished_ids(&events), [("a", InvocationOutcome::Cancelled)]);
    let results = persisted_results(&chat).await;
    assert_eq!(results[0].2, Some(InvocationOutcome::Cancelled));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_in_flight_mutating_awaits_call_then_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let gated = FixtureTool::gated("bash", "held", Arc::new(Notify::new()));
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        mvp_with([gated.clone()]),
    )
    .await;
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let calls = vec![tool_call("a", "bash", r#"{"command":"true"}"#)];
    let exec = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel_task).await });
    timeout(Duration::from_secs(2), gated.started.notified())
        .await
        .expect("mutating tool should start");
    cancel.cancel();
    let batch = timeout(Duration::from_secs(2), exec)
        .await
        .expect("batch")
        .expect("join");
    assert!(
        matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)),
        "{batch:?}"
    );
    assert!(
        gated.returned.load(Ordering::SeqCst),
        "mutating harvest must await call return instead of aborting"
    );
    let mut events = Vec::new();
    recv_until(&mut rx, &mut events, |event| {
        matches!(event, SessionEvent::ToolFinished { .. })
    })
    .await;
    assert_eq!(count_finished(&events, "a"), 1);
    let results = persisted_results(&chat).await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, "a");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_panic_emits_failed_once() {
    let dir = tempfile::tempdir().unwrap();
    let boom = FixtureTool::panicking("read_file");
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::deny_by_default()),
        empty_policy(),
        mvp_with([boom.clone()]),
    )
    .await;
    let batch = run_tool_calls(
        vec![tool_call("a", "read_file", r#"{"target_file":"x"}"#)],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
    let mut events = Vec::new();
    recv_until(&mut rx, &mut events, |event| {
        matches!(event, SessionEvent::ToolFinished { .. })
    })
    .await;
    assert_eq!(finished_ids(&events), [("a", InvocationOutcome::Failed)]);
    assert_eq!(count_finished(&events, "a"), 1);
    let results = persisted_results(&chat).await;
    assert_eq!(results[0].2, Some(InvocationOutcome::Failed));
    assert!(!results[0].1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_panic_finishes_while_sibling_is_still_running() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Arc::new(Notify::new());
    let boom = FixtureTool::panicking("read_file");
    let hang = FixtureTool::gated("grep", "slow", gate.clone());
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        mvp_with([boom, hang]),
    )
    .await;
    let exec = tokio::spawn(async move {
        run_tool_calls(
            vec![
                tool_call("a", "read_file", r#"{"target_file":"x"}"#),
                tool_call("b", "grep", r#"{}"#),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await
    });
    let mut events = Vec::new();
    timeout(
        Duration::from_secs(2),
        recv_until(
            &mut rx,
            &mut events,
            |event| matches!(event, SessionEvent::ToolFinished { call_id, .. } if call_id == "a"),
        ),
    )
    .await
    .expect("panic tool must finish without waiting for the sibling");
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::ToolFinished {
                call_id,
                outcome: InvocationOutcome::Failed,
                ..
            } if call_id == "a"
        )),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            SessionEvent::ToolFinished { call_id, .. } if call_id == "b"
        )),
        "hanging sibling must still be running: {events:?}"
    );
    gate.notify_one();
    let batch = timeout(Duration::from_secs(2), exec)
        .await
        .expect("batch should finish after sibling is released")
        .expect("join");
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
    let results = persisted_results(&chat).await;
    assert!(
        results
            .iter()
            .any(|(id, _, outcome, _)| id == "a" && *outcome == Some(InvocationOutcome::Failed)),
        "{results:?}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_bash_finishes_while_pump_still_emits_deltas() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    let cancel = CancellationToken::new();
    let calls = vec![tool_call(
        "a",
        "bash",
        r#"{"command":"printf 'one\n'; sleep 0.4; printf 'two\n'","block_until_ms":0}"#,
    )];
    let exec = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel).await });
    let mut events = Vec::new();
    recv_until(
        &mut rx,
        &mut events,
        |event| matches!(event, SessionEvent::ToolFinished { call_id, .. } if call_id == "a"),
    )
    .await;
    match events.last() {
        Some(SessionEvent::ToolFinished {
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            ..
        }) => {}
        other => panic!("background spawn must finish successfully: {other:?}"),
    }
    let saw_later_delta = timeout(Duration::from_secs(2), async {
        loop {
            let event = rx.recv().await.expect("event");
            let matched = matches!(
                &event,
                SessionEvent::ToolOutputDelta { call_id, text, .. }
                    if call_id == "a" && text.contains('t')
            );
            events.push(event);
            if matched {
                return true;
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        saw_later_delta,
        "pump must still emit deltas after ToolFinished: {events:?}"
    );
    let batch = timeout(Duration::from_secs(2), exec)
        .await
        .expect("batch")
        .expect("join");
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
    assert_eq!(count_finished(&events, "a"), 1);
    let results = persisted_results(&chat).await;
    assert_eq!(results[0].2, Some(InvocationOutcome::Succeeded));
    assert!(results[0].3.contains("task_id:"));
}

#[tokio::test]
async fn timeout_outcome_does_not_depend_on_error_keywords() {
    let dir = tempfile::tempdir().unwrap();
    let timed_out =
        FixtureTool::with_outcome("read_file", InvocationOutcome::TimedOut, "still working");
    assert!(!contains_error_keyword("still working"));
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::deny_by_default()),
        empty_policy(),
        mvp_with([timed_out.clone()]),
    )
    .await;
    let _ = run_tool_calls(
        vec![tool_call("a", "read_file", r#"{"target_file":"x"}"#)],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    let mut events = Vec::new();
    recv_until(&mut rx, &mut events, |event| {
        matches!(event, SessionEvent::ToolFinished { .. })
    })
    .await;
    assert_eq!(finished_ids(&events), [("a", InvocationOutcome::TimedOut)]);
    let results = persisted_results(&chat).await;
    assert_eq!(results[0].2, Some(InvocationOutcome::TimedOut));
    assert_eq!(results[0].3, "still working");
    assert!(!contains_error_keyword(&results[0].3));
}

#[tokio::test]
async fn cancel_outcome_does_not_depend_on_error_keywords() {
    let dir = tempfile::tempdir().unwrap();
    let cancelled =
        FixtureTool::with_outcome("read_file", InvocationOutcome::Cancelled, "quiet halt");
    assert!(!contains_error_keyword("quiet halt"));
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::deny_by_default()),
        empty_policy(),
        mvp_with([cancelled.clone()]),
    )
    .await;
    let _ = run_tool_calls(
        vec![tool_call("a", "read_file", r#"{"target_file":"x"}"#)],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    let mut events = Vec::new();
    recv_until(&mut rx, &mut events, |event| {
        matches!(event, SessionEvent::ToolFinished { .. })
    })
    .await;
    assert_eq!(finished_ids(&events), [("a", InvocationOutcome::Cancelled)]);
    let results = persisted_results(&chat).await;
    assert_eq!(results[0].2, Some(InvocationOutcome::Cancelled));
    assert_eq!(results[0].3, "quiet halt");
    assert!(!results[0].1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kill_task_uses_mutation_lock_key_none_when_file_write_lock_active() {
    let dir = tempfile::tempdir().unwrap();
    let holder_gate = Arc::new(Notify::new());
    let holder = FixtureTool::gated("write_file", "held", holder_gate.clone());
    let kill = FixtureTool::succeeding("kill_task", "killed");
    let (ctx, _chat, _rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        mvp_with([holder.clone(), kill.clone()]),
    )
    .await;
    let cancel = CancellationToken::new();
    let calls = vec![
        tool_call("a", "write_file", r#"{"path":"out.txt","content":"x"}"#),
        tool_call("b", "kill_task", r#"{"task_id":"b-1"}"#),
    ];
    let holder_started = holder.started.notified();
    tokio::pin!(holder_started);
    let kill_started = kill.started.notified();
    tokio::pin!(kill_started);
    let exec = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel).await });
    timeout(Duration::from_secs(2), holder_started)
        .await
        .expect("write_file holder should start");
    // kill_task must start executing without waiting for write_file's write lock to release!
    timeout(Duration::from_secs(2), kill_started)
        .await
        .expect("kill_task should use MutationLockKey::None and start while write_file is active");
    holder_gate.notify_one();
    let _ = timeout(Duration::from_secs(2), exec)
        .await
        .expect("exec completed");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fast_background_command_emits_task_started_before_task_completed_and_preserves_deltas() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    let cancel = CancellationToken::new();
    let calls = vec![tool_call(
        "call-1",
        "bash",
        r#"{"command":"printf 'fast-out\\n'","block_until_ms":0}"#,
    )];
    let exec = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel).await });
    let mut saw_started = false;
    let mut saw_fast_out_delta = false;
    let mut saw_completed = false;
    let timeout_result = timeout(Duration::from_secs(5), async {
        while let Some(event) = rx.recv().await {
            match event {
                SessionEvent::TaskStarted { .. } => {
                    assert!(!saw_completed, "TaskStarted must arrive before TaskCompleted");
                    saw_started = true;
                }
                SessionEvent::ToolOutputDelta { text, .. } => {
                    if text.contains("fast-out") {
                        assert!(!saw_completed, "fast-out ToolOutputDelta must arrive before TaskCompleted");
                        saw_fast_out_delta = true;
                    }
                }
                SessionEvent::TaskCompleted { .. } => {
                    assert!(saw_started, "TaskStarted must arrive before TaskCompleted");
                    assert!(saw_fast_out_delta, "fast-out delta must arrive before TaskCompleted");
                    saw_completed = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await;
    assert!(timeout_result.is_ok(), "event stream timed out");
    assert!(saw_started, "SessionEvent::TaskStarted must be emitted");
    assert!(saw_fast_out_delta, "ToolOutputDelta with fast-out must be emitted");
    assert!(saw_completed, "SessionEvent::TaskCompleted must be emitted");
    let _ = timeout(Duration::from_secs(2), exec)
        .await
        .expect("batch completed");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_bash_marks_checkpoint_taint_background_task() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _chat, _rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    let cancel = CancellationToken::new();

    // 1. Immediate background via block_until_ms=0
    ctx.rewind.begin_prompt(1);
    assert!(
        !ctx.rewind.open_taints().unwrap_or_default().contains(&CheckpointTaint::BackgroundTask),
        "fresh rewind point must not have BackgroundTask taint"
    );
    let calls = vec![tool_call(
        "call-bg",
        "bash",
        r#"{"command":"sleep 0.2","block_until_ms":0}"#,
    )];
    let _ = run_tool_calls(calls, &ctx, &cancel).await;
    assert!(
        ctx.rewind.open_taints().unwrap_or_default().contains(&CheckpointTaint::BackgroundTask),
        "explicit background bash must mark CheckpointTaint::BackgroundTask on open rewind point"
    );

    // 2. block_until_ms expiry handoff to background
    ctx.rewind.begin_prompt(2);
    let calls = vec![tool_call(
        "call-block",
        "bash",
        r#"{"command":"sleep 0.3","block_until_ms":50}"#,
    )];
    let _ = run_tool_calls(calls, &ctx, &cancel).await;
    assert!(
        ctx.rewind.open_taints().unwrap_or_default().contains(&CheckpointTaint::BackgroundTask),
        "block_until_ms expiry handoff to background must mark CheckpointTaint::BackgroundTask"
    );
}
